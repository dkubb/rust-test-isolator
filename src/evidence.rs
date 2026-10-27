//! Versioned JSONL evidence (ARCHITECTURE Section 11.1).
//!
//! Standard output carries one self-contained object per line: one
//! task observation for every planned task, then one run summary. The
//! summary repeats every terminal task in canonical plan order, so an
//! embedding caller determines the verdict from the last line alone
//! without reconstructing timing.
//!
//! The supported schema versions are an enumeration, so an unknown
//! version is not an inhabitant: [`crate::evidence::SchemaVersion::parse`] fails closed
//! rather than admitting a version this build cannot interpret. The
//! run identity is a digest of the recorded inputs computed at
//! construction, so it can never disagree with the snapshot,
//! selector, mode, options, and tool versions it names; identical
//! invocations therefore share it, which is what makes it a
//! correlation key rather than a temporary-directory name.
//!
//! Canonical ordering lives in the model, not here. The run summary
//! already keys its outcomes by task identity and the JSON object
//! already keys its entries, so the renderer walks what it is given
//! and has no ordering decision left to get wrong.

#![expect(
    clippy::implicit_return,
    reason = "the renderer uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible composition is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from schema version to rendered document"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "the composer factors one helper per evidence object so each field set reads beside its type"
)]
#![expect(
    clippy::struct_field_names,
    reason = "ARCHITECTURE Section 11.1 names the run identity field; the model keeps the documented spelling"
)]

/// The canonical JSON value model the renderer emits.
#[path = "evidence/json.rs"]
pub mod json;

use crate::cli::{Mode, Workflow};
use crate::discover::current::{ExcludedFunction, FunctionDisposition, FunctionSelection};
use crate::evidence::json::{Key, KnownKey, Object, Value};
use crate::failure::FailureClass;
use crate::model::contract::{
    ClassTag, ContractPrefix, ContractSet, LegacyContractPrefix,
    LegacyContractPrefixWidening as ContractPrefixWidening, Property, Unit,
};
use crate::model::digest::{Digest, Encoder};
use crate::model::function::{
    FunctionId, FunctionKey, Owner, TargetFunction, TraitPath, Visibility,
};
use crate::model::mutation::MutationCandidate;
use crate::model::repository::{AbsolutePath, Error as RepositoryError, RepositorySnapshot};
use crate::model::selection::FunctionQuery;
use crate::model::selector::{Selector, SelectorKind};
use crate::model::task::{
    AggregateVerdict, Capture, CoverageClaim, CoverageDimension, Diagnostic, ExternalCommand,
    JobLimit, MutationApplicability, MutationEvidence, MutationFailure, MutationFailures,
    Observation, RunSummary, SourceLocation, SourcePosition, Task, TaskFailure, TaskId,
    TaskOutcome, TaskScope, TerminalState, UncoveredItem, UncoveredItems,
};
use crate::process::{ChildRequest, ChildResult, Completion, StdoutCapture};
use alloc::collections::{BTreeMap, BTreeSet};
use core::error;
use core::fmt::{self, Write as _};
use core::iter::once;
use core::num::NonZeroU64;
use std::path::PathBuf;

/// The domain tag every run digest starts from, so a digest of this
/// product's inputs can never coincide with one taken elsewhere.
pub const RUN_ID_DOMAIN: &str = "rust-test-isolator/run-id";

/// One invariant-bearing legacy contract-prefix widening proof.
///
/// Construction is private to evidence composition. Callers can render the
/// proof, but cannot manufacture malformed, equal, sibling, or contradictory
/// prefix pairs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyContractPrefixWidening {
    /// The class-specific structural proof.
    proof: LegacyContractPrefixWideningProof,
}

/// The two closed test classes a widening proof can inhabit.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LegacyContractPrefixWideningProof {
    /// A unit-contract widening.
    Unit(ContractPrefixWidening<Unit>),
    /// A property-contract widening.
    Property(ContractPrefixWidening<Property>),
}

/// One class's equality-quotiented legacy prefix preflight.
///
/// Frozen [`Ord`] selects one deterministic exact current representative for
/// each equal projection. The final check uses the separate structural view,
/// so published wire order cannot hide a proper descendant.
struct LegacyContractPrefixPreflight<Class: ClassTag> {
    /// One exact current representative for each distinct legacy projection.
    representatives: BTreeMap<LegacyContractPrefix<Class>, ContractPrefix<Class>>,
}

impl<Class: ClassTag> LegacyContractPrefixPreflight<Class> {
    /// Starts one empty, typed equality quotient.
    #[inline]
    #[must_use]
    const fn new() -> Self {
        Self {
            representatives: BTreeMap::new(),
        }
    }

    /// Retains the first deterministic representative of every projection.
    fn retain(&mut self, contracts: &ContractSet<Class>) {
        for prefix in contracts.prefixes() {
            self.representatives
                .entry(prefix.legacy_projection())
                .or_insert_with(|| prefix.clone());
        }
    }

    /// Returns the first strict ancestry proof in structural order.
    fn widening(self) -> Option<ContractPrefixWidening<Class>> {
        let mut representatives = self.representatives.into_iter().collect::<Vec<_>>();
        representatives.sort_by(|(first, _), (second, _)| first.structural_cmp(second));
        representatives
            .iter()
            .zip(representatives.iter().skip(1))
            .find_map(|((_, ancestor), (_, descendant))| {
                ContractPrefixWidening::from_projected_order(ancestor.clone(), descendant.clone())
            })
    }
}

impl fmt::Display for LegacyContractPrefixWidening {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.proof {
            LegacyContractPrefixWideningProof::Unit(proof) => write!(f, "{proof}"),
            LegacyContractPrefixWideningProof::Property(proof) => write!(f, "{proof}"),
        }
    }
}

/// One failure while composing evidence.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the evidence refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A frozen schema cannot represent reference or lifetime arguments.
    LegacyExtendedOwner {
        /// The requested incompatible schema.
        schema_version: SchemaVersion,
    },
    /// An older schema cannot express exhaustive current-function selection.
    LegacyAllFunctions {
        /// The requested incompatible schema.
        schema_version: SchemaVersion,
    },
    /// An older schema cannot express a process contract.
    LegacyBinaryEntrypoint {
        /// The requested incompatible schema.
        schema_version: SchemaVersion,
    },
    /// The JSON document could not be composed.
    Json {
        /// The underlying composition failure.
        source: json::Error,
    },
    /// A consumer offered a schema version this build cannot
    /// interpret, so the evidence fails closed.
    UnsupportedSchemaVersion {
        /// The refused version text.
        version: String,
    },
    /// A model count cannot fit the JSON integer carrier.
    IntegerOutOfRange {
        /// The count's semantic domain.
        domain: &'static str,
        /// The refused platform-sized count.
        value: usize,
    },
    /// A bounded artifact presentation path could not be composed.
    ArtifactPath {
        /// The exact repository-path composition refusal.
        source: RepositoryError,
    },
    /// A legacy schema would erase owner detail from distinct current tasks.
    LegacyTaskIdentityCollision {
        /// The checked legacy projection collision.
        collision: LegacyTaskIdentityCollision,
    },
    /// A legacy schema would widen one current contract scope through a
    /// strict ancestor projection.
    LegacyContractPrefixWidening {
        /// The lossy legacy schema.
        schema_version: SchemaVersion,
        /// The proven strict legacy prefix widening.
        widening: Box<LegacyContractPrefixWidening>,
    },
}

/// Proof that one legacy schema projects two distinct current tasks onto one
/// task identity.
///
/// Its fields are private so callers cannot construct a current-schema
/// collision, repeat one current identity, or attach an unrelated projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyTaskIdentityCollision {
    /// The checked lossy legacy schema.
    schema_version: SchemaVersion,
    /// The first checked distinct current identity.
    first: Box<TaskId>,
    /// The second checked distinct current identity.
    second: Box<TaskId>,
    /// The checked equal legacy projection.
    projected: Box<TaskId>,
}

impl LegacyTaskIdentityCollision {
    /// Builds the proof exactly when the two distinct current tasks collide
    /// under a legacy projection.
    fn new(schema_version: SchemaVersion, first: &Task, second: &Task) -> Option<Self> {
        if schema_version >= SchemaVersion::V11 || first.id() == second.id() {
            return None;
        }
        let projected = wire_task_key(schema_version, first);
        if projected != wire_task_key(schema_version, second) {
            return None;
        }
        Some(Self {
            schema_version,
            first: Box::new(first.id().clone()),
            second: Box::new(second.id().clone()),
            projected: Box::new(projected),
        })
    }

    /// The lossy legacy schema.
    #[inline]
    #[must_use]
    pub const fn schema_version(&self) -> SchemaVersion {
        self.schema_version
    }

    /// The first distinct current task identity.
    #[inline]
    #[must_use]
    pub fn first(&self) -> &TaskId {
        &self.first
    }

    /// The second distinct current task identity.
    #[inline]
    #[must_use]
    pub fn second(&self) -> &TaskId {
        &self.second
    }

    /// The one legacy task identity both current tasks project to.
    #[inline]
    #[must_use]
    pub fn projected(&self) -> &TaskId {
        &self.projected
    }
}

impl fmt::Display for Error {
    #[inline]
    #[expect(
        clippy::use_debug,
        reason = "a refused schema version is untrusted input; Debug formatting escapes it"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LegacyExtendedOwner { schema_version } => write!(
                f,
                "evidence schema {schema_version} cannot represent reference or lifetime arguments"
            ),
            Self::LegacyAllFunctions { schema_version } => write!(
                f,
                "evidence schema {schema_version} cannot represent all-functions selection"
            ),
            Self::LegacyBinaryEntrypoint { schema_version } => write!(
                f,
                "evidence schema {schema_version} cannot represent binary-entrypoint contracts"
            ),
            Self::Json { source } => write!(f, "evidence could not be composed: {source}"),
            Self::UnsupportedSchemaVersion { version } => write!(
                f,
                "evidence schema version {version:?} is not supported by this build"
            ),
            Self::IntegerOutOfRange { domain, value } => {
                write!(
                    f,
                    "{domain} {value} cannot fit the evidence integer carrier"
                )
            }
            Self::ArtifactPath { source } => {
                write!(
                    f,
                    "artifact presentation path could not be composed: {source}"
                )
            }
            Self::LegacyTaskIdentityCollision { collision } => write!(
                f,
                "evidence schema {} projects distinct tasks {} and {} to {}",
                collision.schema_version(),
                collision.first(),
                collision.second(),
                collision.projected()
            ),
            Self::LegacyContractPrefixWidening {
                schema_version,
                widening,
            } => write!(f, "evidence schema {schema_version} projects {widening}"),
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
            Self::Json { source } => Some(source),
            Self::ArtifactPath { source } => Some(source),
            Self::LegacyAllFunctions { .. }
            | Self::LegacyExtendedOwner { .. }
            | Self::LegacyBinaryEntrypoint { .. }
            | Self::UnsupportedSchemaVersion { .. }
            | Self::IntegerOutOfRange { .. }
            | Self::LegacyTaskIdentityCollision { .. }
            | Self::LegacyContractPrefixWidening { .. } => None,
        }
    }
}

impl From<json::Error> for Error {
    #[inline]
    fn from(source: json::Error) -> Self {
        Self::Json { source }
    }
}

/// One supported evidence schema version.
///
/// Only supported versions are inhabitants, so an unknown version
/// cannot be carried past the parser and every consumer that holds
/// one holds a version this build understands.
#[expect(
    clippy::exhaustive_enums,
    reason = "the supported schema versions are closed per build: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SchemaVersion {
    /// The initial schema.
    V1,
    /// Adds terminal cause and retained invocation-artifact paths.
    V2,
    /// Adds truthful taskless evidence for failures before a plan exists.
    V3,
    /// Adds additive execution, postflight, cleanup, and termination evidence.
    V4,
    /// Adds Cargo configuration, source-lock, and inherited-environment
    /// provenance.
    V5,
    /// Adds complete planned-task failure context and exact observed commands.
    V6,
    /// Adds structured failure identity and observed pre-plan child refusals.
    V7,
    /// Retains every completed pre-plan child and source-acquisition call that
    /// jointly caused a refusal.
    V8,
    /// Adds normalized composable target selection and per-query disposition.
    V9,
    /// Adds explicit mutation applicability evidence for zero generated mutants.
    V10,
    /// Retains supported generic trait arguments in structured owner identity.
    V11,
    /// Adds standard binary-entrypoint process contracts.
    V12,
    /// Adds exhaustive current-function selection and inventory evidence.
    V13,
    /// Adds combined coverage-mutation workflow evidence.
    V14,
    /// Retains reference and lifetime arguments in trait owner identity.
    V15,
}

impl SchemaVersion {
    /// The version this build emits.
    pub const CURRENT: Self = Self::V13;

    /// The version number carried on the wire.
    #[inline]
    #[must_use]
    pub const fn number(self) -> u64 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
            Self::V3 => 3,
            Self::V4 => 4,
            Self::V5 => 5,
            Self::V6 => 6,
            Self::V7 => 7,
            Self::V8 => 8,
            Self::V9 => 9,
            Self::V10 => 10,
            Self::V11 => 11,
            Self::V12 => 12,
            Self::V13 => 13,
            Self::V14 => 14,
            Self::V15 => 15,
        }
    }

    /// Parses one schema version from a consumer's input.
    ///
    /// # Errors
    ///
    /// Returns an error for every version this build does not
    /// support, including versions newer than this one: an unknown
    /// version fails closed rather than being interpreted as the
    /// nearest supported one.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        match text {
            "1" => Ok(Self::V1),
            "2" => Ok(Self::V2),
            "3" => Ok(Self::V3),
            "4" => Ok(Self::V4),
            "5" => Ok(Self::V5),
            "6" => Ok(Self::V6),
            "7" => Ok(Self::V7),
            "8" => Ok(Self::V8),
            "9" => Ok(Self::V9),
            "10" => Ok(Self::V10),
            "11" => Ok(Self::V11),
            "12" => Ok(Self::V12),
            "13" => Ok(Self::V13),
            "14" => Ok(Self::V14),
            "15" => Ok(Self::V15),
            unsupported => Err(Error::UnsupportedSchemaVersion {
                version: unsupported.to_owned(),
            }),
        }
    }
}

/// How one invocation reached its terminal summary.
#[expect(
    clippy::exhaustive_enums,
    reason = "the terminal causes are a closed evidence vocabulary"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunTermination {
    /// The invocation reached ordinary completion, including fail-fast.
    Completed,
    /// The invocation owner requested interruption.
    Interrupted,
    /// The cancellation authority was poisoned, so the cause is indeterminate.
    Indeterminate,
}

impl RunTermination {
    /// The stable JSONL name.
    #[inline]
    #[must_use]
    const fn name(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Indeterminate => "indeterminate",
        }
    }
}

/// One bounded run-phase refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PhaseFailure {
    /// The stable broad failure class.
    class: FailureClass,
    /// The bounded human diagnostic.
    detail: Diagnostic,
}

impl PhaseFailure {
    /// Records one bounded run-phase refusal.
    #[inline]
    #[must_use]
    fn new(class: FailureClass, detail: &str) -> Self {
        Self {
            class,
            detail: Diagnostic::bounded(detail),
        }
    }
}

/// The closed execution-phase presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RunExecution {
    /// Task execution and report collection completed.
    Completed,
    /// Setup, execution, or report collection refused.
    Refused(PhaseFailure),
}

/// The closed postflight-phase presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RunPostflight {
    /// Every recorded input remained stable.
    Stable,
    /// Input stability could not be established.
    Refused(PhaseFailure),
}

/// The closed cleanup-phase presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RunCleanup {
    /// The invocation-owned root was removed.
    Removed,
    /// Cleanup refused and these roots were proven retained.
    Retained(BTreeSet<AbsolutePath>),
    /// Cleanup refused without proving a reportable retained path.
    Unverified(PhaseFailure),
}

/// Cleanup presentation attached to one terminal run summary.
///
/// The carrier contains cloneable presentation values only. Descriptor,
/// root-token, reader, child, and aggregate-budget authority remain with the
/// invocation owner.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunFinalization {
    /// Whether planned execution and report collection completed.
    execution: RunExecution,
    /// Whether recorded inputs remained stable.
    postflight: RunPostflight,
    /// The exact cleanup result.
    cleanup: RunCleanup,
    /// The cause that ended the invocation.
    termination: RunTermination,
}

impl RunFinalization {
    /// Ordinary completion after successful cleanup.
    #[inline]
    #[must_use]
    const fn completed() -> Self {
        Self {
            execution: RunExecution::Completed,
            postflight: RunPostflight::Stable,
            cleanup: RunCleanup::Removed,
            termination: RunTermination::Completed,
        }
    }

    /// Constructs unreachable schema states for evidence-boundary tests.
    ///
    /// Production construction stays closed until the pipeline owner can
    /// supply constructive post-cleanup evidence.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn for_test(termination: RunTermination, retained_artifacts: Vec<AbsolutePath>) -> Self {
        Self {
            execution: RunExecution::Completed,
            postflight: RunPostflight::Stable,
            cleanup: RunCleanup::Retained(retained_artifacts.into_iter().collect()),
            termination,
        }
    }
}

/// The stable terminal cause of one failure before a plan exists.
#[expect(
    clippy::exhaustive_enums,
    reason = "schema V3 closes the pre-plan terminal-cause vocabulary"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanlessCause {
    /// No cancellation was requested; an ordinary refusal ended the invocation.
    Open,
    /// Fail-fast cancellation was already requested.
    FailFast,
    /// Caller-owned interruption ended the invocation.
    Interrupt,
    /// The cancellation authority was poisoned and failed closed.
    Poisoned,
}

impl PlanlessCause {
    /// The stable JSONL name.
    #[inline]
    #[must_use]
    const fn name(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::FailFast => "fail_fast",
            Self::Interrupt => "interrupt",
            Self::Poisoned => "poisoned",
        }
    }

    /// The run termination derived without inventing a verdict.
    #[inline]
    #[must_use]
    const fn termination(self) -> &'static str {
        match self {
            Self::Interrupt => "interrupted",
            Self::Open | Self::FailFast | Self::Poisoned => "failed",
        }
    }
}

/// A cancellation cause that can constructively accompany child evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanlessCancellationCause {
    /// Fail-fast cancellation was already requested.
    FailFast,
    /// Caller-owned interruption ended the invocation.
    Interrupt,
    /// The cancellation authority was poisoned and failed closed.
    Poisoned,
}

impl From<PlanlessCancellationCause> for PlanlessCause {
    #[inline]
    fn from(cause: PlanlessCancellationCause) -> Self {
        match cause {
            PlanlessCancellationCause::FailFast => Self::FailFast,
            PlanlessCancellationCause::Interrupt => Self::Interrupt,
            PlanlessCancellationCause::Poisoned => Self::Poisoned,
        }
    }
}

/// The pre-plan stage that produced bounded failure evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanlessStage {
    /// Initial selector parsing.
    Selector,
    /// Repository and execution-input preflight.
    Preflight,
    /// Change-set resolution.
    Resolve,
    /// Changed-function discovery.
    Discovery,
    /// Repository metadata acquisition.
    Metadata,
    /// One required tool or platform probe.
    Probe,
    /// Contract convention mapping.
    ContractMapping,
    /// Typed task-plan construction.
    Planning,
    /// Mutation listing acquisition.
    MutationListing,
}

impl PlanlessStage {
    /// The stable JSONL name.
    #[inline]
    #[must_use]
    const fn stage_name(self) -> &'static str {
        match self {
            Self::Selector => "selector",
            Self::Preflight => "preflight",
            Self::Resolve => "resolve",
            Self::Discovery => "discovery",
            Self::Metadata => "metadata",
            Self::Probe => "probe",
            Self::ContractMapping => "contract_mapping",
            Self::Planning => "planning",
            Self::MutationListing => "mutation_listing",
        }
    }
}

/// The exact subset of pre-plan stages that may own an ordinary child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanlessChildStage {
    /// Repository metadata acquisition.
    Metadata,
    /// One required tool or platform probe.
    Probe,
    /// Contract mapping projected one completed test inventory.
    ContractMapping,
}

impl PlanlessChildStage {
    /// Projects the narrow child domain into the public stage vocabulary.
    #[inline]
    #[must_use]
    pub(crate) const fn child_planless_stage(self) -> PlanlessStage {
        match self {
            Self::Metadata => PlanlessStage::Metadata,
            Self::Probe => PlanlessStage::Probe,
            Self::ContractMapping => PlanlessStage::ContractMapping,
        }
    }

    /// Every constructible child stage, in projection order.
    #[cfg(test)]
    #[inline]
    #[must_use]
    const fn every() -> [Self; 3] {
        [Self::Metadata, Self::Probe, Self::ContractMapping]
    }
}

/// The exact pre-plan Git phase whose call observed cancellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanlessGitStage {
    /// Repository-root and immutable-input snapshot capture.
    Preflight,
    /// Selector dispatch and normalized change resolution.
    Resolve,
    /// Source-tree reads used to discover and attribute targets.
    Discovery,
}

impl PlanlessGitStage {
    /// Projects the Git source stage into the ordinary pre-plan vocabulary.
    #[inline]
    #[must_use]
    pub(crate) const fn planless(self) -> PlanlessStage {
        match self {
            Self::Preflight => PlanlessStage::Preflight,
            Self::Resolve => PlanlessStage::Resolve,
            Self::Discovery => PlanlessStage::Discovery,
        }
    }

    /// The stable V3 JSONL stage name.
    #[inline]
    #[must_use]
    const fn name(self) -> &'static str {
        match self {
            Self::Preflight => "git_preflight",
            Self::Resolve => "git_resolve",
            Self::Discovery => "git_discovery",
        }
    }

    /// Every constructible Git stage in wire order.
    #[cfg(test)]
    #[inline]
    #[must_use]
    const fn every() -> [Self; 3] {
        [Self::Preflight, Self::Resolve, Self::Discovery]
    }
}

/// The exact mutation listing requested before plan construction.
#[expect(
    clippy::exhaustive_enums,
    reason = "the listing path vocabulary is closed by the mutation acquisition contract"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListingKindPresentation {
    /// The initial repository-wide candidate listing.
    Initial,
    /// The global selection-proof listing.
    Global,
    /// One target listing preserving the caller's original target index.
    Target {
        /// The original target index.
        index: u64,
    },
}

/// A generated listing request stripped of every affine capability.
///
/// This presentation contains only the exact child request, absolute output
/// name, and local limit. It cannot open the artifact, identify an owned-root
/// token, reserve budget, or execute the child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRequestPresentation {
    /// The exact command that was admitted or refused.
    child: ChildRequest,
    /// The root-bound output path stripped to absolute presentation.
    output: AbsolutePath,
    /// The request-local byte limit.
    limit: NonZeroU64,
}

impl ArtifactRequestPresentation {
    /// Strips one exact root-bound request to presentation-only evidence.
    #[inline]
    #[must_use]
    pub(crate) const fn new(child: ChildRequest, output: AbsolutePath, limit: NonZeroU64) -> Self {
        Self {
            child,
            output,
            limit,
        }
    }

    /// Constructs presentation-only input in evidence-boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    const fn for_test(child: ChildRequest, output: AbsolutePath, limit: NonZeroU64) -> Self {
        Self::new(child, output, limit)
    }
}

/// One logical Git invocation stripped of runner and process authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GitInvocationPresentation {
    /// One command against the repository's ordinary index.
    Repository {
        /// The exact logical Git argument vector.
        arguments: Vec<String>,
    },
    /// One command against an invocation-owned index.
    Indexed {
        /// The exact invocation-owned index path.
        index_file: PathBuf,
        /// The exact logical Git argument vector.
        arguments: Vec<String>,
    },
}

/// The closed Git projection that refused one completed child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitProjectionPresentation {
    /// The configured command boundary could not project complete output.
    Command,
    /// Repository snapshot acquisition rejected completed output.
    Snapshot,
    /// Selector resolution rejected completed output.
    Resolve,
    /// Diff normalization rejected completed output.
    Normalize,
    /// Source lookup or reading rejected completed output.
    SourceRead,
}

impl GitProjectionPresentation {
    /// The stable V7 projection name.
    #[inline]
    #[must_use]
    const fn name(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Snapshot => "snapshot",
            Self::Resolve => "resolve",
            Self::Normalize => "normalize",
            Self::SourceRead => "source_read",
        }
    }
}

/// Whether one successful Git acquisition returned source bytes or proved
/// the exact path absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceAcquisitionPresentation {
    /// Git returned one UTF-8 source blob.
    Present,
    /// Git proved the exact source path absent.
    Absent,
}

impl SourceAcquisitionPresentation {
    /// The stable V7 source-state name.
    #[inline]
    #[must_use]
    const fn name(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
        }
    }
}

/// One exact successful Git source acquisition stripped of runner authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitAcquisitionPresentation {
    /// The exact repository-relative source path.
    file: String,
    /// Whether acquisition returned bytes or proved absence.
    state: SourceAcquisitionPresentation,
    /// The logical repository or indexed invocation.
    invocation: GitInvocationPresentation,
    /// The request stripped of affine authority.
    request: ArtifactRequestPresentation,
    /// The completed child's bounded result.
    child: ChildResult,
    /// The complete artifact byte count.
    written_bytes: u64,
}

impl GitAcquisitionPresentation {
    /// Binds one exact observed source acquisition for taskless evidence.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the frozen V7 constructor remains available to compatibility tests"
        )
    )]
    #[inline]
    #[must_use]
    pub(crate) const fn new(
        file: String,
        state: SourceAcquisitionPresentation,
        invocation: GitInvocationPresentation,
        request: ArtifactRequestPresentation,
        child: ChildResult,
        written_bytes: u64,
    ) -> Self {
        Self {
            file,
            state,
            invocation,
            request,
            child,
            written_bytes,
        }
    }
}

/// One completed child request and result stripped of process authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompletedChildPresentation {
    /// The exact child request.
    request: ChildRequest,
    /// The completed child's bounded result.
    child: ChildResult,
}

impl CompletedChildPresentation {
    /// Binds one completed child to the exact request that produced it.
    #[inline]
    #[must_use]
    pub(crate) const fn new(request: ChildRequest, child: ChildResult) -> Self {
        Self { request, child }
    }
}

/// One exact successful Git call stripped of runner authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitCallPresentation {
    /// The logical repository or indexed invocation.
    invocation: GitInvocationPresentation,
    /// The request stripped of affine authority.
    request: ArtifactRequestPresentation,
    /// The completed child's bounded result.
    child: ChildResult,
    /// The complete artifact byte count.
    written_bytes: u64,
}

impl GitCallPresentation {
    /// Binds one exact observed successful Git call for taskless evidence.
    #[inline]
    #[must_use]
    pub(crate) const fn new(
        invocation: GitInvocationPresentation,
        request: ArtifactRequestPresentation,
        child: ChildResult,
        written_bytes: u64,
    ) -> Self {
        Self {
            invocation,
            request,
            child,
            written_bytes,
        }
    }
}

/// One exact successful Git source acquisition with a constructively non-empty
/// sequence of calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitSourceAcquisitionPresentation {
    /// The exact repository-relative source path.
    file: String,
    /// Whether acquisition returned bytes or proved absence.
    state: SourceAcquisitionPresentation,
    /// The required first call in causal order.
    first: GitCallPresentation,
    /// Every later call in causal order.
    rest: Vec<GitCallPresentation>,
}

impl GitSourceAcquisitionPresentation {
    /// Binds one acquisition to one or more exact successful calls.
    #[inline]
    #[must_use]
    pub(crate) const fn new(
        file: String,
        state: SourceAcquisitionPresentation,
        first: GitCallPresentation,
        rest: Vec<GitCallPresentation>,
    ) -> Self {
        Self {
            file,
            state,
            first,
            rest,
        }
    }

    /// Iterates every call in causal order.
    fn calls(&self) -> impl Iterator<Item = &GitCallPresentation> {
        once(&self.first).chain(self.rest.iter())
    }
}

/// One constructively non-empty sequence of completed children.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlanlessCompletedChildren {
    /// The required first child in causal order.
    first: CompletedChildPresentation,
    /// Every later child in causal order.
    rest: Vec<CompletedChildPresentation>,
}

impl PlanlessCompletedChildren {
    /// Iterates every child in causal order.
    fn iter(&self) -> impl Iterator<Item = &CompletedChildPresentation> {
        once(&self.first).chain(self.rest.iter())
    }
}

/// One constructively non-empty sequence of source acquisitions.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlanlessGitSourceAcquisitions {
    /// The required first acquisition in causal order.
    first: GitSourceAcquisitionPresentation,
    /// Every later acquisition in causal order.
    rest: Vec<GitSourceAcquisitionPresentation>,
}

impl PlanlessGitSourceAcquisitions {
    /// Iterates every acquisition in causal order.
    fn iter(&self) -> impl Iterator<Item = &GitSourceAcquisitionPresentation> {
        once(&self.first).chain(self.rest.iter())
    }
}

/// At least two exact acquisitions that jointly caused one source refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlanlessGitAcquisitions {
    /// The first acquisition in causal order.
    first: GitAcquisitionPresentation,
    /// The required second acquisition.
    second: GitAcquisitionPresentation,
    /// Every later acquisition in causal order.
    rest: Vec<GitAcquisitionPresentation>,
}

impl PlanlessGitAcquisitions {
    /// Iterates every acquisition in causal order.
    fn iter(&self) -> impl Iterator<Item = &GitAcquisitionPresentation> {
        [&self.first, &self.second]
            .into_iter()
            .chain(self.rest.iter())
    }
}

/// The three constructively valid Git cancellation transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlanlessGitState {
    /// Cancellation closed the outer Git boundary before artifact setup.
    BoundaryBeforeStart,
    /// Configured process admission closed before a child started.
    ProcessBeforeStart {
        /// The exact artifact request stripped of affine authority.
        request: ArtifactRequestPresentation,
        /// The event-time aggregate budget observation.
        aggregate_used_bytes: u64,
    },
    /// The configured process child was stopped, reaped, and joined.
    ProcessStartedAndReaped {
        /// The exact artifact request stripped of affine authority.
        request: ArtifactRequestPresentation,
        /// The unchanged reaped child observation.
        child: ChildResult,
        /// The descriptor-proven committed prefix length.
        written_bytes: u64,
        /// The event-time aggregate budget observation.
        aggregate_used_bytes: u64,
    },
}

/// Whether cancellation happened before a child started or after exact reap.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlanlessChildState {
    /// No child was spawned.
    BeforeStart,
    /// The exact child started and was constructively reaped.
    StartedAndReaped {
        /// The reaped child's bounded observation.
        child: ChildResult,
    },
}

/// Whether listing cancellation happened before a child or after a committed
/// artifact prefix was retained.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlanlessListingState {
    /// No child was spawned and no artifact bytes were written.
    BeforeStart,
    /// The child was reaped and an exact committed prefix remains.
    StartedAndReaped {
        /// The reaped child's bounded observation.
        child: ChildResult,
        /// Bytes committed to the retained artifact and aggregate budget.
        written_bytes: u64,
    },
}

/// The closed bounded failure vocabulary for schema V3 taskless evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlanlessFailureKind {
    /// An ordinary pre-plan refusal with no child cancellation.
    Refusal {
        /// The stage that refused.
        stage: PlanlessStage,
        /// The public failure class.
        class: FailureClass,
        /// The bounded human diagnostic.
        detail: Diagnostic,
    },
    /// A child completed before parsing or projection refused.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the frozen V7 wire variant remains renderable")
    )]
    ChildRefusal {
        /// The metadata or probe stage that refused.
        stage: PlanlessChildStage,
        /// The exact child request.
        request: ChildRequest,
        /// The public failure class.
        class: FailureClass,
        /// The bounded human diagnostic.
        detail: Diagnostic,
        /// The completed child's bounded result.
        child: ChildResult,
    },
    /// One or more children completed before parsing or projection refused.
    CausalChildRefusal {
        /// The metadata or probe stage that refused.
        stage: PlanlessChildStage,
        /// Every completed child in causal order; at least one is required.
        children: Box<PlanlessCompletedChildren>,
        /// The public failure class.
        class: FailureClass,
        /// The bounded human diagnostic.
        detail: Diagnostic,
    },
    /// Metadata or probe cancellation with exact optional reaped evidence.
    ChildCancellation {
        /// The metadata or probe stage that was cancelled.
        stage: PlanlessChildStage,
        /// The exact child request.
        request: ChildRequest,
        /// The closed cancellation cause.
        cause: PlanlessCancellationCause,
        /// The public failure class.
        class: FailureClass,
        /// The bounded human diagnostic.
        detail: Diagnostic,
        /// Exact prestart or reaped state.
        state: PlanlessChildState,
        /// Earlier completed inventory children, in their exact issue order.
        prior_children: Vec<CompletedChildPresentation>,
    },
    /// Git cancellation retaining exact logical and optional process evidence.
    GitCancellation {
        /// The exact pre-plan Git phase.
        stage: PlanlessGitStage,
        /// The logical repository or indexed invocation.
        invocation: GitInvocationPresentation,
        /// The closed cancellation cause.
        cause: PlanlessCancellationCause,
        /// The public failure class.
        class: FailureClass,
        /// The bounded human diagnostic.
        detail: Diagnostic,
        /// Exact boundary, process-prestart, or reaped state.
        state: PlanlessGitState,
    },
    /// A Git child completed before a later source-owned projection refused.
    GitRefusal {
        /// The exact pre-plan Git phase.
        stage: PlanlessGitStage,
        /// The logical repository or indexed invocation.
        invocation: GitInvocationPresentation,
        /// The source-owned projection that rejected the completed output.
        projection: GitProjectionPresentation,
        /// The request stripped of affine authority.
        request: ArtifactRequestPresentation,
        /// The public failure class.
        class: FailureClass,
        /// The bounded human diagnostic.
        detail: Diagnostic,
        /// The completed child's bounded result.
        child: ChildResult,
        /// The complete artifact byte count.
        written_bytes: u64,
    },
    /// Several successful Git source acquisitions jointly caused one later
    /// source-owned projection refusal.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the frozen V7 wire variant remains renderable")
    )]
    GitSourceRefusal {
        /// The exact pre-plan Git phase.
        stage: PlanlessGitStage,
        /// The source-owned projection that rejected the acquisitions.
        projection: GitProjectionPresentation,
        /// Every exact acquisition in causal order; at least two are required.
        acquisitions: Box<PlanlessGitAcquisitions>,
        /// The public failure class.
        class: FailureClass,
        /// The bounded human diagnostic.
        detail: Diagnostic,
    },
    /// One or more successful Git source acquisitions, each retaining every
    /// causal call, jointly caused one later source-owned projection refusal.
    CausalGitSourceRefusal {
        /// The exact pre-plan Git phase.
        stage: PlanlessGitStage,
        /// The source-owned projection that rejected the acquisitions.
        projection: GitProjectionPresentation,
        /// Every exact acquisition in causal order; at least one is required.
        acquisitions: Box<PlanlessGitSourceAcquisitions>,
        /// The public failure class.
        class: FailureClass,
        /// The bounded human diagnostic.
        detail: Diagnostic,
    },
    /// Mutation listing cancellation with bounded artifact presentation.
    ListingCancellation {
        /// The deterministic listing identity.
        listing: ListingKindPresentation,
        /// The request stripped of affine authority.
        request: ArtifactRequestPresentation,
        /// The closed cancellation cause.
        cause: PlanlessCancellationCause,
        /// The public failure class.
        class: FailureClass,
        /// The bounded human diagnostic.
        detail: Diagnostic,
        /// Exact prestart or reaped artifact state.
        state: PlanlessListingState,
        /// The aggregate-used snapshot at cancellation observation.
        aggregate_used_bytes: u64,
    },
    /// A mutation listing completed before parsing or projection refused.
    ListingRefusal {
        /// The deterministic listing identity.
        listing: ListingKindPresentation,
        /// The request stripped of affine authority.
        request: ArtifactRequestPresentation,
        /// The public failure class.
        class: FailureClass,
        /// The bounded human diagnostic.
        detail: Diagnostic,
        /// The completed child's bounded result.
        child: ChildResult,
        /// The complete artifact byte count.
        written_bytes: u64,
    },
}

/// One bounded, taskless failure presentation.
///
/// Construction remains private because only the pipeline owner can convert a
/// real refusal or cancellation without fabricating lifecycle evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanlessFailure(PlanlessFailureKind);

impl PlanlessFailure {
    /// Constructs one ordinary refusal at its exact source boundary.
    #[inline]
    #[must_use]
    pub(crate) fn refusal(stage: PlanlessStage, class: FailureClass, detail: &str) -> Self {
        Self(PlanlessFailureKind::Refusal {
            stage,
            class,
            detail: Diagnostic::bounded(detail),
        })
    }

    /// Constructs one ordinary post-child refusal from exact lifecycle evidence.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the frozen V7 constructor remains available to compatibility tests"
        )
    )]
    #[inline]
    #[must_use]
    pub(crate) fn child_refusal(
        stage: PlanlessChildStage,
        request: ChildRequest,
        class: FailureClass,
        detail: &str,
        child: ChildResult,
    ) -> Self {
        Self(PlanlessFailureKind::ChildRefusal {
            stage,
            request,
            class,
            detail: Diagnostic::bounded(detail),
            child,
        })
    }

    /// Constructs one schema-V8 post-child refusal from one or more exact
    /// completed children in causal order.
    #[inline]
    #[must_use]
    pub(crate) fn causal_child_refusal(
        stage: PlanlessChildStage,
        first: CompletedChildPresentation,
        rest: Vec<CompletedChildPresentation>,
        class: FailureClass,
        detail: &str,
    ) -> Self {
        Self(PlanlessFailureKind::CausalChildRefusal {
            stage,
            children: Box::new(PlanlessCompletedChildren { first, rest }),
            class,
            detail: Diagnostic::bounded(detail),
        })
    }

    /// Constructs one before-start child cancellation from lifecycle evidence.
    #[inline]
    #[must_use]
    pub(crate) fn child_before_start(
        stage: PlanlessChildStage,
        request: ChildRequest,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
        prior_children: Vec<CompletedChildPresentation>,
    ) -> Self {
        Self(PlanlessFailureKind::ChildCancellation {
            stage,
            request,
            cause,
            class,
            detail: Diagnostic::bounded(detail),
            state: PlanlessChildState::BeforeStart,
            prior_children,
        })
    }

    /// Constructs one reaped child cancellation from lifecycle evidence.
    #[inline]
    #[must_use]
    pub(crate) fn child_started(
        stage: PlanlessChildStage,
        request: ChildRequest,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
        child: ChildResult,
        prior_children: Vec<CompletedChildPresentation>,
    ) -> Self {
        Self(PlanlessFailureKind::ChildCancellation {
            stage,
            request,
            cause,
            class,
            detail: Diagnostic::bounded(detail),
            state: PlanlessChildState::StartedAndReaped { child },
            prior_children,
        })
    }

    /// Constructs one Git cancellation before configured process setup.
    #[inline]
    #[must_use]
    pub(crate) fn git_boundary_before_start(
        stage: PlanlessGitStage,
        invocation: GitInvocationPresentation,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
    ) -> Self {
        Self(PlanlessFailureKind::GitCancellation {
            stage,
            invocation,
            cause,
            class,
            detail: Diagnostic::bounded(detail),
            state: PlanlessGitState::BoundaryBeforeStart,
        })
    }

    /// Constructs one configured Git cancellation before child start.
    #[inline]
    #[must_use]
    pub(crate) fn git_process_before_start(
        stage: PlanlessGitStage,
        invocation: GitInvocationPresentation,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
        request: ArtifactRequestPresentation,
        aggregate_used_bytes: u64,
    ) -> Self {
        Self(PlanlessFailureKind::GitCancellation {
            stage,
            invocation,
            cause,
            class,
            detail: Diagnostic::bounded(detail),
            state: PlanlessGitState::ProcessBeforeStart {
                request,
                aggregate_used_bytes,
            },
        })
    }

    /// Constructs one configured Git cancellation after constructive reap.
    #[expect(
        clippy::too_many_arguments,
        reason = "the source supplies every independent Git evidence coordinate"
    )]
    #[inline]
    #[must_use]
    pub(crate) fn git_process_started(
        stage: PlanlessGitStage,
        invocation: GitInvocationPresentation,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
        request: ArtifactRequestPresentation,
        child: ChildResult,
        written_bytes: u64,
        aggregate_used_bytes: u64,
    ) -> Self {
        Self(PlanlessFailureKind::GitCancellation {
            stage,
            invocation,
            cause,
            class,
            detail: Diagnostic::bounded(detail),
            state: PlanlessGitState::ProcessStartedAndReaped {
                request,
                child,
                written_bytes,
                aggregate_used_bytes,
            },
        })
    }

    /// Constructs one completed Git refusal from exact artifact evidence.
    #[expect(
        clippy::too_many_arguments,
        reason = "the source supplies every independent Git evidence coordinate"
    )]
    #[inline]
    #[must_use]
    pub(crate) fn git_refusal(
        stage: PlanlessGitStage,
        invocation: GitInvocationPresentation,
        projection: GitProjectionPresentation,
        request: ArtifactRequestPresentation,
        class: FailureClass,
        detail: &str,
        child: ChildResult,
        written_bytes: u64,
    ) -> Self {
        Self(PlanlessFailureKind::GitRefusal {
            stage,
            invocation,
            projection,
            request,
            class,
            detail: Diagnostic::bounded(detail),
            child,
            written_bytes,
        })
    }

    /// Constructs one completed Git refusal jointly caused by at least two
    /// exact source acquisitions.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the frozen V7 constructor remains available to compatibility tests"
        )
    )]
    #[inline]
    #[must_use]
    pub(crate) fn git_source_refusal(
        stage: PlanlessGitStage,
        projection: GitProjectionPresentation,
        first: GitAcquisitionPresentation,
        second: GitAcquisitionPresentation,
        rest: Vec<GitAcquisitionPresentation>,
        class: FailureClass,
        detail: &str,
    ) -> Self {
        Self(PlanlessFailureKind::GitSourceRefusal {
            stage,
            projection,
            acquisitions: Box::new(PlanlessGitAcquisitions {
                first,
                second,
                rest,
            }),
            class,
            detail: Diagnostic::bounded(detail),
        })
    }

    /// Constructs one schema-V8 completed Git refusal jointly caused by one or
    /// more exact source acquisitions in causal order.
    #[inline]
    #[must_use]
    pub(crate) fn causal_git_source_refusal(
        stage: PlanlessGitStage,
        projection: GitProjectionPresentation,
        first: GitSourceAcquisitionPresentation,
        rest: Vec<GitSourceAcquisitionPresentation>,
        class: FailureClass,
        detail: &str,
    ) -> Self {
        Self(PlanlessFailureKind::CausalGitSourceRefusal {
            stage,
            projection,
            acquisitions: Box::new(PlanlessGitSourceAcquisitions { first, rest }),
            class,
            detail: Diagnostic::bounded(detail),
        })
    }

    /// Constructs one before-start listing cancellation from lifecycle evidence.
    #[inline]
    #[must_use]
    pub(crate) fn listing_before_start(
        listing: ListingKindPresentation,
        request: ArtifactRequestPresentation,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
        aggregate_used_bytes: u64,
    ) -> Self {
        Self(PlanlessFailureKind::ListingCancellation {
            listing,
            request,
            cause,
            class,
            detail: Diagnostic::bounded(detail),
            state: PlanlessListingState::BeforeStart,
            aggregate_used_bytes,
        })
    }

    /// Constructs one reaped listing cancellation from lifecycle evidence.
    #[inline]
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "the source supplies every independent listing evidence coordinate"
    )]
    pub(crate) fn listing_started(
        listing: ListingKindPresentation,
        request: ArtifactRequestPresentation,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
        child: ChildResult,
        written_bytes: u64,
        aggregate_used_bytes: u64,
    ) -> Self {
        Self(PlanlessFailureKind::ListingCancellation {
            listing,
            request,
            cause,
            class,
            detail: Diagnostic::bounded(detail),
            state: PlanlessListingState::StartedAndReaped {
                child,
                written_bytes,
            },
            aggregate_used_bytes,
        })
    }

    /// Constructs one completed listing refusal from exact artifact evidence.
    #[inline]
    #[must_use]
    pub(crate) fn listing_refusal(
        listing: ListingKindPresentation,
        request: ArtifactRequestPresentation,
        class: FailureClass,
        detail: &str,
        child: ChildResult,
        written_bytes: u64,
    ) -> Self {
        Self(PlanlessFailureKind::ListingRefusal {
            listing,
            request,
            class,
            detail: Diagnostic::bounded(detail),
            child,
            written_bytes,
        })
    }

    /// Constructs one ordinary refusal in evidence-boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn refusal_for_test(stage: PlanlessStage, class: FailureClass, detail: &str) -> Self {
        Self::refusal(stage, class, detail)
    }

    /// Constructs one before-start child cancellation in boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn child_before_start_for_test(
        stage: PlanlessChildStage,
        request: ChildRequest,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
    ) -> Self {
        Self::child_before_start(stage, request, cause, class, detail, Vec::new())
    }

    /// Constructs one started child cancellation in boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn child_started_for_test(
        stage: PlanlessChildStage,
        request: ChildRequest,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
        child: ChildResult,
    ) -> Self {
        Self::child_started(stage, request, cause, class, detail, child, Vec::new())
    }

    /// Constructs one before-start listing cancellation in boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn listing_before_start_for_test(
        listing: ListingKindPresentation,
        request: ArtifactRequestPresentation,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
        aggregate_used_bytes: u64,
    ) -> Self {
        Self::listing_before_start(listing, request, cause, class, detail, aggregate_used_bytes)
    }

    /// Constructs one started listing cancellation in boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "the final-form test supplies every independent evidence coordinate"
    )]
    fn listing_started_for_test(
        listing: ListingKindPresentation,
        request: ArtifactRequestPresentation,
        cause: PlanlessCancellationCause,
        class: FailureClass,
        detail: &str,
        child: ChildResult,
        written_bytes: u64,
        aggregate_used_bytes: u64,
    ) -> Self {
        Self::listing_started(
            listing,
            request,
            cause,
            class,
            detail,
            child,
            written_bytes,
            aggregate_used_bytes,
        )
    }

    /// The terminal cause carried by this bounded presentation.
    #[inline]
    #[must_use]
    const fn cause(&self) -> PlanlessCause {
        match &self.0 {
            PlanlessFailureKind::Refusal { .. }
            | PlanlessFailureKind::ChildRefusal { .. }
            | PlanlessFailureKind::CausalChildRefusal { .. }
            | PlanlessFailureKind::GitRefusal { .. }
            | PlanlessFailureKind::GitSourceRefusal { .. }
            | PlanlessFailureKind::CausalGitSourceRefusal { .. }
            | PlanlessFailureKind::ListingRefusal { .. } => PlanlessCause::Open,
            PlanlessFailureKind::ChildCancellation { cause, .. }
            | PlanlessFailureKind::GitCancellation { cause, .. }
            | PlanlessFailureKind::ListingCancellation { cause, .. } => match cause {
                PlanlessCancellationCause::FailFast => PlanlessCause::FailFast,
                PlanlessCancellationCause::Interrupt => PlanlessCause::Interrupt,
                PlanlessCancellationCause::Poisoned => PlanlessCause::Poisoned,
            },
        }
    }
}

/// Taskless evidence, introduced in schema V3, for one pre-plan failure.
///
/// This carrier deliberately has no production constructor in this owner. The
/// direct pipeline successor may construct it only while projecting an exact
/// existing refusal; callers cannot fabricate child or artifact lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvocationFailure {
    /// The schema version this evidence is emitted under.
    schema_version: SchemaVersion,
    /// The caller's exact optional unnormalized selector input.
    selector: Option<String>,
    /// The caller's exact unnormalized function-query inputs.
    functions: Vec<String>,
    /// Whether the caller requested exhaustive current-function selection.
    all_functions: bool,
    /// The requested verification workflow.
    workflow: Workflow,
    /// The requested outer job bound.
    jobs: JobLimit,
    /// Whether the caller enabled fail-fast scheduling.
    fail_fast: bool,
    /// Whether the caller requested verbose presentation.
    verbose: bool,
    /// The closed bounded pre-plan failure.
    failure: PlanlessFailure,
    /// Canonical cleanup-proven retained presentation paths.
    retained_artifacts: BTreeSet<AbsolutePath>,
}

impl InvocationFailure {
    /// Constructs one exact taskless failure at the pipeline boundary.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) fn new(
        selector: &str,
        mode: Mode,
        jobs: JobLimit,
        fail_fast: bool,
        verbose: bool,
        failure: PlanlessFailure,
        retained_artifacts: Vec<AbsolutePath>,
    ) -> Self {
        Self::new_selection(
            Some(selector),
            &[],
            false,
            mode,
            jobs,
            fail_fast,
            verbose,
            failure,
            retained_artifacts,
        )
    }

    /// Constructs one taskless failure from the complete raw target request.
    #[inline]
    #[must_use]
    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "taskless evidence binds the complete raw request and terminal refusal"
    )]
    pub(crate) fn new_selection(
        selector: Option<&str>,
        functions: &[String],
        all_functions: bool,
        mode: Mode,
        jobs: JobLimit,
        fail_fast: bool,
        verbose: bool,
        failure: PlanlessFailure,
        retained_artifacts: Vec<AbsolutePath>,
    ) -> Self {
        Self::new_workflow_selection(
            selector,
            functions,
            all_functions,
            mode.into(),
            jobs,
            fail_fast,
            verbose,
            failure,
            retained_artifacts,
        )
    }

    /// Constructs one taskless failure from a complete workflow request.
    #[inline]
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "taskless evidence binds the complete raw request and terminal refusal"
    )]
    pub(crate) fn new_workflow_selection(
        selector: Option<&str>,
        functions: &[String],
        all_functions: bool,
        workflow: Workflow,
        jobs: JobLimit,
        fail_fast: bool,
        verbose: bool,
        failure: PlanlessFailure,
        retained_artifacts: Vec<AbsolutePath>,
    ) -> Self {
        Self {
            schema_version: if queries_have_extended_owners(functions) {
                SchemaVersion::V15
            } else if workflow == Workflow::CoverageMutation {
                SchemaVersion::V14
            } else {
                SchemaVersion::CURRENT
            },
            selector: selector.map(str::to_owned),
            functions: functions.to_vec(),
            all_functions,
            workflow,
            jobs,
            fail_fast,
            verbose,
            failure,
            retained_artifacts: retained_artifacts.into_iter().collect(),
        }
    }

    /// Constructs currently unreachable projection input in boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn for_test(
        selector: &str,
        mode: Mode,
        jobs: JobLimit,
        fail_fast: bool,
        verbose: bool,
        failure: PlanlessFailure,
        retained_artifacts: Vec<AbsolutePath>,
    ) -> Self {
        Self::new(
            selector,
            mode,
            jobs,
            fail_fast,
            verbose,
            failure,
            retained_artifacts,
        )
    }

    /// Selects one frozen schema for compatibility tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn with_schema_version_for_test(
        mut self,
        schema_version: SchemaVersion,
    ) -> Self {
        self.schema_version = schema_version;
        self
    }

    /// The sole taskless event for this failed invocation.
    ///
    /// # Errors
    ///
    /// Returns an error if a bounded presentation cannot be composed as
    /// canonical JSON.
    #[inline]
    #[expect(
        clippy::too_many_lines,
        reason = "the taskless event keeps its complete versioned field set together"
    )]
    pub fn event(&self) -> Result<Event, Error> {
        if self.schema_version < SchemaVersion::V15 && queries_have_extended_owners(&self.functions)
        {
            return Err(Error::LegacyExtendedOwner {
                schema_version: self.schema_version,
            });
        }
        if self.schema_version < SchemaVersion::V13 && self.all_functions {
            return Err(Error::LegacyAllFunctions {
                schema_version: self.schema_version,
            });
        }
        let cause = self.failure.cause();
        let selection = if self.schema_version >= SchemaVersion::V13 && self.all_functions {
            let mut fields = vec![(
                KnownKey::Kind.into(),
                Value::Text("all-functions".to_owned()),
            )];
            if !self.functions.is_empty() {
                fields.push((
                    KnownKey::Queries.into(),
                    Value::Array(
                        self.functions
                            .iter()
                            .map(|query| Value::Text(query.clone()))
                            .collect(),
                    ),
                ));
            }
            if let Some(selector) = &self.selector {
                fields.push((KnownKey::Selector.into(), Value::Text(selector.clone())));
            }
            (
                KnownKey::Selection.into(),
                Value::Object(Object::from_known(fields)),
            )
        } else if self.schema_version >= SchemaVersion::V9 {
            let kind = match (self.selector.is_some(), self.functions.is_empty()) {
                (true, true) => "change",
                (false, false) => "functions",
                (true, false) => "changed-functions",
                (false, true) => "missing",
            };
            let mut fields = vec![
                (KnownKey::Kind.into(), Value::Text(kind.to_owned())),
                (
                    KnownKey::Queries.into(),
                    Value::Array(
                        self.functions
                            .iter()
                            .map(|query| Value::Text(query.clone()))
                            .collect(),
                    ),
                ),
            ];
            if let Some(selector) = &self.selector {
                fields.push((KnownKey::Selector.into(), Value::Text(selector.clone())));
            }
            (
                KnownKey::Selection.into(),
                Value::Object(Object::from_known(fields)),
            )
        } else {
            (
                KnownKey::Selector.into(),
                Value::Text(self.selector.clone().unwrap_or_default()),
            )
        };
        let workflow = self.workflow.single_mode().map_or_else(
            || {
                (
                    KnownKey::Workflow.into(),
                    Value::Text(self.workflow.name().to_owned()),
                )
            },
            |mode| (KnownKey::Mode.into(), Value::Text(mode.name().to_owned())),
        );
        Ok(Event(Object::from_known(vec![
            (
                KnownKey::SchemaVersion.into(),
                Value::Number(self.schema_version.number()),
            ),
            (
                KnownKey::Event.into(),
                Value::Text("invocation_failure".to_owned()),
            ),
            (KnownKey::Phase.into(), Value::Text("pre_plan".to_owned())),
            selection,
            workflow,
            (
                KnownKey::Jobs.into(),
                Value::Number(u64::from(self.jobs.get())),
            ),
            (KnownKey::FailFast.into(), Value::Bool(self.fail_fast)),
            (KnownKey::Verbose.into(), Value::Bool(self.verbose)),
            (KnownKey::Failure.into(), planless_failure(&self.failure)),
            (
                KnownKey::Termination.into(),
                Value::Text(cause.termination().to_owned()),
            ),
            (
                KnownKey::RetainedArtifacts.into(),
                Value::Array(
                    self.retained_artifacts
                        .iter()
                        .map(|path| Value::Text(path.to_string()))
                        .collect(),
                ),
            ),
        ])))
    }

    /// The canonical one-line taskless JSONL document.
    ///
    /// # Errors
    ///
    /// Returns an error if its sole event cannot be composed.
    #[inline]
    pub fn render(&self) -> Result<String, Error> {
        self.event().map(|event| {
            let mut rendered = event.render();
            rendered.push('\n');
            rendered
        })
    }
}

impl fmt::Display for SchemaVersion {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.number())
    }
}

/// The command-line options that shape one invocation's plan.
#[expect(
    clippy::exhaustive_structs,
    reason = "the option set is closed by ARCHITECTURE Section 3: a new option must break every constructor"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOptions {
    /// The maximum number of outer tasks in flight.
    pub jobs: JobLimit,
    /// Whether scheduling stops after the first decisive failure.
    pub fail_fast: bool,
}

/// One exact resolved function query carried by schema-V9 selection evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectionFunction {
    /// The caller's exact validated query spelling.
    query: String,
    /// The canonical active current function it resolved to.
    target: TargetFunction,
    /// Whether optional Git intersection retained it.
    disposition: FunctionDisposition,
}

/// Whether any validated query needs the extended argument schema.
fn queries_have_extended_owners(queries: &[String]) -> bool {
    queries.iter().any(|text| {
        FunctionQuery::parse_query(text).is_ok_and(|query| {
            // The validated grammar confines both markers to trait arguments.
            query.projection().contains(['&', '\''])
        })
    })
}

/// Whether a selected owner or task outcome needs the extended schema.
fn run_has_extended_owners(selection: &RunSelection, summary: &RunSummary) -> bool {
    selection.has_extended_owners()
        || summary
            .outcomes()
            .any(|outcome| key_has_extended_owner(outcome.task.target().key()))
}

/// Whether one structured owner needs the extended argument schema.
fn key_has_extended_owner(key: &FunctionKey) -> bool {
    matches!(&key.owner, Owner::Trait { trait_path, .. } if trait_path.has_extended_arguments())
}

/// One normalized invocation target selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunSelection {
    /// Every active supported current production function plus exact inactive
    /// exclusions.
    AllFunctions {
        /// Active functions in canonical structured-identity order.
        selected: Vec<TargetFunction>,
        /// Inactive definitions in canonical identity and source order.
        excluded: Vec<ExcludedFunction>,
    },
    /// One normalized Git change with no function filter.
    Change {
        /// The exact validated selector.
        selector: Selector,
    },
    /// Exact active current functions with no Git change.
    Functions {
        /// Every distinct caller query and exact resolution.
        functions: Vec<SelectionFunction>,
    },
    /// Exact active current functions intersected with one Git change.
    ChangedFunctions {
        /// The exact validated selector.
        selector: Selector,
        /// Every distinct caller query and final disposition.
        functions: Vec<SelectionFunction>,
    },
}

impl RunSelection {
    /// Builds selector-only evidence.
    #[inline]
    #[must_use]
    pub(crate) const fn change(selector: Selector) -> Self {
        Self::Change { selector }
    }

    /// Builds function-only evidence from an exact completed selection.
    #[inline]
    #[must_use]
    pub(crate) fn functions(selection: &FunctionSelection) -> Self {
        Self::Functions {
            functions: selection_functions(selection),
        }
    }

    /// Builds changed-function evidence from one exact completed
    /// intersection.
    #[inline]
    #[must_use]
    pub(crate) fn changed_functions(selector: Selector, selection: &FunctionSelection) -> Self {
        Self::ChangedFunctions {
            selector,
            functions: selection_functions(selection),
        }
    }

    /// Whether any selected or excluded owner requires schema V15.
    fn has_extended_owners(&self) -> bool {
        match self {
            Self::AllFunctions { selected, excluded } => {
                selected
                    .iter()
                    .any(|target| key_has_extended_owner(target.key()))
                    || excluded
                        .iter()
                        .any(|entry| key_has_extended_owner(&entry.function.id.key))
            }
            Self::Functions { functions } | Self::ChangedFunctions { functions, .. } => functions
                .iter()
                .any(|function| key_has_extended_owner(function.target.key())),
            Self::Change { .. } => false,
        }
    }

    /// The stable closed selection-kind name.
    #[inline]
    #[must_use]
    pub(crate) const fn name(&self) -> &'static str {
        match self {
            Self::AllFunctions { .. } => "all-functions",
            Self::Change { .. } => "change",
            Self::Functions { .. } => "functions",
            Self::ChangedFunctions { .. } => "changed-functions",
        }
    }

    /// The optional exact Git selector.
    #[inline]
    #[must_use]
    pub(crate) const fn selector(&self) -> Option<&Selector> {
        match self {
            Self::Change { selector } | Self::ChangedFunctions { selector, .. } => Some(selector),
            Self::AllFunctions { .. } | Self::Functions { .. } => None,
        }
    }

    /// Every exact resolved function query.
    #[inline]
    #[must_use]
    fn functions_slice(&self) -> &[SelectionFunction] {
        match self {
            Self::Functions { functions } | Self::ChangedFunctions { functions, .. } => functions,
            Self::AllFunctions { .. } | Self::Change { .. } => &[],
        }
    }

    /// The number of distinct resolved caller queries.
    #[inline]
    #[must_use]
    pub(crate) const fn function_count(&self) -> usize {
        match self {
            Self::AllFunctions { selected, .. } => selected.len(),
            Self::Functions { functions } | Self::ChangedFunctions { functions, .. } => {
                functions.len()
            }
            Self::Change { .. } => 0,
        }
    }

    /// Adds only normalized selection identity to one run-id encoder.
    fn encode(&self, encoder: &mut Encoder, schema_version: SchemaVersion) {
        encoder.field(self.name());
        match self.selector() {
            Some(selector) => encode_selector(encoder, selector.kind()),
            None => {
                encoder.field("");
            }
        }
        match self {
            Self::AllFunctions { selected, excluded } => {
                for target in selected {
                    encode_function_key(
                        encoder,
                        schema_version,
                        &wire_function_key(schema_version, target.key()),
                    );
                    encoder.field("selected");
                }
                for exclusion in excluded {
                    let function = &exclusion.function;
                    encode_function_key(
                        encoder,
                        schema_version,
                        &wire_function_key(schema_version, &function.id.key),
                    );
                    encoder.field("excluded");
                    encoder.field("cfg-inactive");
                    encoder.field(&function.id.file.to_string());
                    encoder.field(&function.id.span.start().to_string());
                    encoder.field(&function.id.span.end().to_string());
                    encoder.field(exclusion.predicate.text());
                    encoder.field("");
                }
            }
            Self::Change { .. } | Self::Functions { .. } | Self::ChangedFunctions { .. } => {
                let normalized = self
                    .functions_slice()
                    .iter()
                    .map(|function| {
                        (
                            wire_function_key(schema_version, function.target.key()),
                            function.disposition,
                        )
                    })
                    .collect::<BTreeSet<_>>();
                for (key, disposition) in normalized {
                    encode_function_key(encoder, schema_version, &key);
                    encoder.field(disposition.name());
                }
            }
        }
        encoder.field("");
    }
}

/// Copies one completed function selection into its evidence-owned carrier.
fn selection_functions(selection: &FunctionSelection) -> Vec<SelectionFunction> {
    selection
        .entries()
        .iter()
        .map(|entry| SelectionFunction {
            query: entry.query().original().to_owned(),
            target: entry.target().clone(),
            disposition: entry.disposition(),
        })
        .collect()
}

/// Adds one normalized selector identity to a run-id encoder.
fn encode_selector(encoder: &mut Encoder, selector: &SelectorKind) {
    encoder.field(selector.name());
    match selector {
        SelectorKind::CurrentChange => encoder.field(""),
        SelectorKind::BaseToHead { start } => encoder.field(start.text()),
    };
}

/// Adds every canonical function-key coordinate to a run-id encoder.
fn encode_function_key(encoder: &mut Encoder, schema_version: SchemaVersion, key: &FunctionKey) {
    encoder.field(key.target.package.text());
    encoder.field(key.target.kind.name());
    encoder.field(key.target.name.text());
    encoder.field(&key.module_path.to_string());
    match &key.owner {
        Owner::Free => {
            encoder.field("free");
        }
        Owner::Inherent { type_path } => {
            encoder.field("inherent");
            encoder.field(&type_path.to_string());
        }
        Owner::Trait {
            trait_path,
            type_path,
        } => {
            encoder.field("trait");
            encoder.field(&wire_trait_path(schema_version, trait_path));
            encoder.field(&type_path.to_string());
        }
    }
    encoder.field(key.name.text());
}

/// One function key projected into the selected schema's identity domain.
fn wire_function_key(schema_version: SchemaVersion, key: &FunctionKey) -> FunctionKey {
    let owner = match &key.owner {
        Owner::Trait {
            trait_path,
            type_path,
        } if schema_version < SchemaVersion::V11 => Owner::Trait {
            trait_path: trait_path.without_arguments(),
            type_path: type_path.clone(),
        },
        Owner::Free => Owner::Free,
        Owner::Inherent { type_path } => Owner::Inherent {
            type_path: type_path.clone(),
        },
        Owner::Trait {
            trait_path,
            type_path,
        } => Owner::Trait {
            trait_path: trait_path.clone(),
            type_path: type_path.clone(),
        },
    };
    FunctionKey {
        target: key.target.clone(),
        module_path: key.module_path.clone(),
        owner,
        name: key.name.clone(),
    }
}

/// One task identity projected into the selected schema's ordering domain.
fn wire_task_key(schema_version: SchemaVersion, task: &Task) -> TaskId {
    TaskId {
        target: wire_function_key(schema_version, &task.id().target),
        discriminator: task.id().discriminator,
    }
}

/// One invocation's deterministic identity (ARCHITECTURE
/// Section 11.1).
///
/// The identity is a digest of the recorded repository snapshot, the
/// effective build configuration, the normalized selector, the mode,
/// the command-line options, and the supported tool versions.
/// Equivalent selector spellings share a normal form and therefore
/// share a run identity; nothing invocation-unique enters the digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunId(Digest);

impl RunId {
    /// The identity of one invocation's recorded inputs.
    #[inline]
    #[must_use]
    pub fn of(
        snapshot: &RepositorySnapshot,
        selector: &SelectorKind,
        mode: Mode,
        options: RunOptions,
    ) -> Self {
        Self::of_schema(snapshot, selector, mode, options, SchemaVersion::CURRENT)
    }

    /// The identity under one supported evidence schema.
    fn of_schema(
        snapshot: &RepositorySnapshot,
        selector: &SelectorKind,
        mode: Mode,
        options: RunOptions,
        schema_version: SchemaVersion,
    ) -> Self {
        let mut encoder = Self::input_encoder(snapshot, schema_version);
        if schema_version >= SchemaVersion::V9 {
            encoder.field("change");
        }
        encode_selector(&mut encoder, selector);
        if schema_version >= SchemaVersion::V9 {
            encoder.field("");
        }
        Self::finish(encoder, mode, options)
    }

    /// The identity of one normalized target selection under one schema.
    fn of_selection_schema(
        snapshot: &RepositorySnapshot,
        selection: &RunSelection,
        mode: Mode,
        options: RunOptions,
        schema_version: SchemaVersion,
    ) -> Self {
        let mut encoder = Self::input_encoder(snapshot, schema_version);
        selection.encode(&mut encoder, schema_version);
        Self::finish(encoder, mode, options)
    }

    /// Encodes every recorded input that precedes target selection.
    fn input_encoder(snapshot: &RepositorySnapshot, schema_version: SchemaVersion) -> Encoder {
        let mut encoder = Encoder::new();
        encoder.field(RUN_ID_DOMAIN);
        encoder.field(&snapshot.root().to_string());
        encoder.field(&snapshot.head().to_string());
        encoder.field(&snapshot.checkout().to_string());
        encoder.field(&snapshot.workspace_root().to_string());
        let configuration = snapshot.build_configuration();
        encoder.field(configuration.target.text());
        encoder.field(configuration.profile.name());
        encoder.field(configuration.features.name());
        if schema_version >= SchemaVersion::V5 {
            let cargo_inputs = snapshot.cargo_execution_inputs();
            encoder.field(&cargo_inputs.configuration_graph().to_string());
            encoder.field(&cargo_inputs.source_lock().to_string());
            encoder.field(&cargo_inputs.inherited_environment().to_string());
        }
        for root in snapshot.excluded_roots() {
            encoder.field(&root.to_string());
        }
        encoder.field("");
        for (tool, version) in snapshot.tool_versions().pins() {
            encoder.field(tool.name());
            if let Some(probe) = snapshot.tool_versions().exact(tool) {
                encoder.field("exact-tool-probe");
                encoder.field(probe.reported_name());
                encoder.field(&probe.version().to_string());
                match probe.build() {
                    Some(build) => {
                        encoder.field("build");
                        encoder.field(build);
                    }
                    None => {
                        encoder.field("no-build");
                    }
                }
            } else {
                encoder.field(&version.to_string());
            }
        }
        encoder.field("");
        encoder
    }

    /// Appends non-selection invocation options and closes the digest.
    fn finish(mut encoder: Encoder, mode: Mode, options: RunOptions) -> Self {
        encoder.field(mode.name());
        encoder.field(&options.jobs.get().to_string());
        encoder.field(if options.fail_fast { "true" } else { "false" });
        Self(encoder.finish())
    }

    /// The digest value.
    #[inline]
    #[must_use]
    pub const fn digest(self) -> Digest {
        self.0
    }
}

impl fmt::Display for RunId {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One already validated evidence object.
///
/// The only constructors are the composers below, so an event that
/// omits a required field or names a key twice cannot reach standard
/// output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event(Object);

impl Event {
    /// The event's object.
    #[inline]
    #[must_use]
    pub const fn object(&self) -> &Object {
        &self.0
    }

    /// The event's canonical single-line rendering.
    #[inline]
    #[must_use]
    pub fn render(&self) -> String {
        self.0.render()
    }
}

/// One invocation's complete evidence (ARCHITECTURE Section 11.1).
///
/// The run identity is derived at construction from the summary's own
/// snapshot and mode together with the selector and options, so the
/// rendered identity always describes the rendered run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// The schema version this evidence is emitted under.
    schema_version: SchemaVersion,
    /// The invocation's deterministic identity.
    run_id: RunId,
    /// The normalized target selection this invocation resolved.
    selection: RunSelection,
    /// The command-line options that shaped the plan.
    options: RunOptions,
    /// The canonical record of the invocation.
    summary: RunSummary,
    /// The terminal cause and cleanup presentation.
    finalization: RunFinalization,
}

/// One injectable coverage-claim evidence boundary.
type ClaimComposer<'composer> = dyn FnMut(CoverageClaim) -> Result<Value, Error> + 'composer;

impl Run {
    /// Composes one invocation's evidence.
    #[inline]
    #[must_use]
    pub fn new(selector: Selector, options: RunOptions, summary: RunSummary) -> Self {
        Self::selected(RunSelection::change(selector), options, summary)
    }

    /// Composes one invocation from an exact normalized schema-V9 selection.
    #[inline]
    #[must_use]
    pub(crate) fn selected(
        selection: RunSelection,
        options: RunOptions,
        summary: RunSummary,
    ) -> Self {
        let schema_version = if run_has_extended_owners(&selection, &summary) {
            SchemaVersion::V15
        } else {
            SchemaVersion::CURRENT
        };
        let run_id = RunId::of_selection_schema(
            summary.snapshot(),
            &selection,
            summary.mode(),
            options,
            schema_version,
        );
        Self {
            schema_version,
            run_id,
            selection,
            options,
            summary,
            finalization: RunFinalization::completed(),
        }
    }

    /// Attaches one terminal cause after explicit cleanup succeeded.
    ///
    /// Earlier execution and postflight results remain unchanged.
    #[inline]
    #[must_use]
    pub(crate) fn after_cleanup(mut self, termination: RunTermination) -> Self {
        self.finalization.cleanup = RunCleanup::Removed;
        self.finalization.termination = termination;
        self
    }

    /// Attaches one root proven retained by a refused cleanup attempt.
    ///
    /// This boundary admits exactly one presentation path. Descriptor,
    /// root-token, reader, child, and budget authority stay with the
    /// invocation owner.
    #[inline]
    #[must_use]
    pub(crate) fn after_cleanup_refusal(
        mut self,
        termination: RunTermination,
        retained: AbsolutePath,
    ) -> Self {
        self.finalization.cleanup = RunCleanup::Retained(BTreeSet::from([retained]));
        self.finalization.termination = termination;
        self
    }

    /// Attaches one planned execution or report-collection refusal.
    #[inline]
    #[must_use]
    pub(crate) fn after_execution_refusal(mut self, class: FailureClass, detail: &str) -> Self {
        self.finalization.execution = RunExecution::Refused(PhaseFailure::new(class, detail));
        self
    }

    /// Attaches one postflight input-stability refusal.
    #[inline]
    #[must_use]
    pub(crate) fn after_postflight_refusal(mut self, class: FailureClass, detail: &str) -> Self {
        self.finalization.postflight = RunPostflight::Refused(PhaseFailure::new(class, detail));
        self
    }

    /// Attaches one path-free cleanup refusal.
    #[inline]
    #[must_use]
    pub(crate) fn after_unverified_cleanup(
        mut self,
        termination: RunTermination,
        detail: &str,
    ) -> Self {
        self.finalization.cleanup =
            RunCleanup::Unverified(PhaseFailure::new(FailureClass::Repository, detail));
        self.finalization.termination = termination;
        self
    }

    /// Selects one supported schema in evidence-boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "legacy compatibility fixtures are selector-backed by construction"
    )]
    fn with_schema_version_for_test(mut self, schema_version: SchemaVersion) -> Self {
        self.schema_version = schema_version;
        self.run_id = if schema_version >= SchemaVersion::V9 {
            RunId::of_selection_schema(
                self.summary.snapshot(),
                &self.selection,
                self.summary.mode(),
                self.options,
                schema_version,
            )
        } else if matches!(self.selection, RunSelection::AllFunctions { .. }) {
            self.run_id
        } else {
            let selector = self
                .selection
                .selector()
                .expect("legacy schema compatibility fixtures require a Git selector");
            RunId::of_schema(
                self.summary.snapshot(),
                selector.kind(),
                self.summary.mode(),
                self.options,
                schema_version,
            )
        };
        self
    }

    /// Attaches unreachable finalization input in evidence-boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn with_finalization_for_test(
        mut self,
        termination: RunTermination,
        retained_artifacts: Vec<AbsolutePath>,
    ) -> Self {
        self.finalization = RunFinalization::for_test(termination, retained_artifacts);
        self
    }

    /// The schema version this evidence is emitted under.
    #[inline]
    #[must_use]
    pub const fn schema_version(&self) -> SchemaVersion {
        self.schema_version
    }

    /// The invocation's deterministic identity.
    #[inline]
    #[must_use]
    pub const fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Every event, in emission order: one observation per planned
    /// task in canonical plan order, then the run summary.
    ///
    /// # Errors
    ///
    /// Returns an error when an evidence object could not be
    /// composed.
    #[inline]
    pub fn events(&self) -> Result<Vec<Event>, Error> {
        self.composed_events(&mut coverage_claim)
    }

    /// Every event after the fixed schema has composed its known keys.
    fn composed_events(&self, compose_claim: &mut ClaimComposer<'_>) -> Result<Vec<Event>, Error> {
        let mut events: Vec<Event> = Vec::new();
        let outcomes = self.wire_outcomes()?;
        for outcome in &outcomes {
            events.push(self.task_event(outcome, compose_claim)?);
        }
        events.push(self.summary_event(&outcomes, compose_claim)?);
        Ok(events)
    }

    /// Every outcome in one injective selected-schema task order.
    fn wire_outcomes(&self) -> Result<Vec<&TaskOutcome>, Error> {
        if self.schema_version < SchemaVersion::V15
            && run_has_extended_owners(&self.selection, &self.summary)
        {
            return Err(Error::LegacyExtendedOwner {
                schema_version: self.schema_version,
            });
        }
        if self.schema_version < SchemaVersion::V13
            && matches!(&self.selection, RunSelection::AllFunctions { .. })
        {
            return Err(Error::LegacyAllFunctions {
                schema_version: self.schema_version,
            });
        }
        let mut outcomes = self.summary.outcomes().collect::<Vec<_>>();
        if self.schema_version < SchemaVersion::V12
            && (outcomes
                .iter()
                .any(|outcome| outcome.task.target().visibility() == Visibility::BinaryEntrypoint)
                || self
                    .selection
                    .functions_slice()
                    .iter()
                    .any(|function| function.target.visibility() == Visibility::BinaryEntrypoint))
        {
            return Err(Error::LegacyBinaryEntrypoint {
                schema_version: self.schema_version,
            });
        }
        outcomes.sort_by_key(|outcome| wire_task_key(self.schema_version, &outcome.task));
        for (first, second) in outcomes.iter().zip(outcomes.iter().skip(1)) {
            if let Some(collision) =
                LegacyTaskIdentityCollision::new(self.schema_version, &first.task, &second.task)
            {
                return Err(Error::LegacyTaskIdentityCollision { collision });
            }
        }
        if self.schema_version < SchemaVersion::V11 {
            let mut unit_prefixes = LegacyContractPrefixPreflight::<Unit>::new();
            let mut property_prefixes = LegacyContractPrefixPreflight::<Property>::new();
            for outcome in &outcomes {
                match outcome.task.scope() {
                    TaskScope::TestUnit { unit }
                    | TaskScope::CoverageUnit { unit }
                    | TaskScope::MutationUnit { unit } => unit_prefixes.retain(unit),
                    TaskScope::TestUnitAndProperty { unit, property } => {
                        unit_prefixes.retain(unit);
                        property_prefixes.retain(property);
                    }
                    TaskScope::CoverageProperty { property }
                    | TaskScope::MutationProperty { property } => {
                        property_prefixes.retain(property);
                    }
                }
            }
            if let Some(proof) = unit_prefixes.widening() {
                return Err(Error::LegacyContractPrefixWidening {
                    schema_version: self.schema_version,
                    widening: Box::new(LegacyContractPrefixWidening {
                        proof: LegacyContractPrefixWideningProof::Unit(proof),
                    }),
                });
            }
            if let Some(proof) = property_prefixes.widening() {
                return Err(Error::LegacyContractPrefixWidening {
                    schema_version: self.schema_version,
                    widening: Box::new(LegacyContractPrefixWidening {
                        proof: LegacyContractPrefixWideningProof::Property(proof),
                    }),
                });
            }
        }
        Ok(outcomes)
    }

    /// The complete JSONL document, one event per line.
    ///
    /// # Errors
    ///
    /// Returns an error when an evidence object could not be
    /// composed.
    #[inline]
    pub fn render(&self) -> Result<String, Error> {
        self.render_with(&mut coverage_claim)
    }

    /// Renders with an injectable claim composer for refusal testing.
    fn render_with(&self, compose_claim: &mut ClaimComposer<'_>) -> Result<String, Error> {
        let mut rendered = String::new();
        for event in self.composed_events(compose_claim)? {
            rendered.push_str(&event.render());
            rendered.push('\n');
        }
        Ok(rendered)
    }

    /// The fields every event carries (ARCHITECTURE Section 11.1).
    fn common(&self, event: &str) -> Vec<(Key, Value)> {
        let snapshot = self.summary.snapshot();
        let mut entries = vec![
            (
                KnownKey::SchemaVersion.into(),
                Value::Number(self.schema_version.number()),
            ),
            (KnownKey::Event.into(), Value::Text(event.to_owned())),
            (KnownKey::RunId.into(), Value::Text(self.run_id.to_string())),
            (
                KnownKey::Head.into(),
                Value::Text(snapshot.head().to_string()),
            ),
            (
                KnownKey::Checkout.into(),
                Value::Text(snapshot.checkout().to_string()),
            ),
        ];
        if self.schema_version >= SchemaVersion::V5 {
            entries.push((
                KnownKey::CargoExecutionInputs.into(),
                cargo_execution_inputs(snapshot),
            ));
        }
        if let Some(selector) = self.selection.selector() {
            entries.extend([
                (
                    KnownKey::Selector.into(),
                    Value::Text(selector.original().to_owned()),
                ),
                (
                    KnownKey::SelectorKind.into(),
                    Value::Text(selector.kind().name().to_owned()),
                ),
            ]);
        }
        if self.schema_version >= SchemaVersion::V9 {
            entries.push((
                KnownKey::Selection.into(),
                selection_value(self.schema_version, &self.selection),
            ));
        }
        entries.extend([
            (
                KnownKey::Mode.into(),
                Value::Text(self.summary.mode().name().to_owned()),
            ),
            (
                KnownKey::Jobs.into(),
                Value::Number(u64::from(self.options.jobs.get())),
            ),
            (
                KnownKey::FailFast.into(),
                Value::Bool(self.options.fail_fast),
            ),
            (KnownKey::Tools.into(), tools(snapshot)),
        ]);
        entries
    }

    /// One task observation event.
    fn task_event(
        &self,
        outcome: &TaskOutcome,
        compose_claim: &mut ClaimComposer<'_>,
    ) -> Result<Event, Error> {
        let mut entries = self.common("task_observation");
        entries.push((
            KnownKey::TaskId.into(),
            Value::Text(wire_task_id(self.schema_version, &outcome.task)),
        ));
        entries.push((
            KnownKey::Target.into(),
            Value::Text(wire_target(self.schema_version, &outcome.task.id().target)),
        ));
        entries.push((
            KnownKey::TaskKind.into(),
            Value::Text(outcome.task.id().discriminator.name().to_owned()),
        ));
        entries.push((
            KnownKey::TargetDetail.into(),
            target_detail(self.schema_version, outcome.task.target()),
        ));
        entries.push((
            KnownKey::Contracts.into(),
            contracts(self.schema_version, outcome.task.scope()),
        ));
        entries.push((
            KnownKey::State.into(),
            Value::Text(wire_state(self.schema_version, &outcome.state).to_owned()),
        ));
        match &outcome.state {
            TerminalState::Passed { observation } => {
                entries.push((KnownKey::Observation.into(), observed(observation)));
            }
            TerminalState::Failed {
                observation,
                failure,
            } => {
                entries.push((KnownKey::Observation.into(), observed(observation)));
                entries.push((
                    KnownKey::Failure.into(),
                    task_failure(
                        self.schema_version,
                        failure,
                        observation,
                        &outcome.task,
                        self.summary.snapshot(),
                    ),
                ));
            }
            TerminalState::Refused { class, detail } => {
                entries.push((
                    KnownKey::Failure.into(),
                    task_refusal(
                        self.schema_version,
                        *class,
                        detail,
                        &outcome.task,
                        self.summary.snapshot(),
                    ),
                ));
            }
            TerminalState::NotApplicable { reason } => {
                if self.schema_version >= SchemaVersion::V10 {
                    entries.push((
                        KnownKey::MutationApplicability.into(),
                        mutation_applicability(*reason),
                    ));
                } else {
                    entries.push((
                        KnownKey::Observation.into(),
                        observed(&Observation::blank()),
                    ));
                    entries.push((KnownKey::MutationEvidence.into(), empty_mutation_evidence()));
                }
            }
            TerminalState::Withheld { .. } => {}
        }
        if let Some(claim) = outcome.state.terminal_coverage_claim() {
            entries.push((KnownKey::CoverageClaim.into(), compose_claim(*claim)?));
        }
        if let Some(evidence) = outcome.state.terminal_mutation_evidence() {
            entries.push((
                KnownKey::MutationEvidence.into(),
                mutation_evidence(evidence),
            ));
        }
        Ok(Event(Object::from_known(entries)))
    }

    /// The run summary event.
    #[expect(
        clippy::too_many_lines,
        reason = "the summary keeps its complete versioned field set together"
    )]
    fn summary_event(
        &self,
        outcomes: &[&TaskOutcome],
        compose_claim: &mut ClaimComposer<'_>,
    ) -> Result<Event, Error> {
        let mut entries = self.common("run_summary");
        entries.push((
            KnownKey::Verdict.into(),
            Value::Text(wire_verdict(self.schema_version, self.summary.verdict()).to_owned()),
        ));
        entries.push((
            KnownKey::TaskCount.into(),
            Value::Number(u64::try_from(self.summary.count()).unwrap_or(u64::MAX)),
        ));
        match self.schema_version {
            SchemaVersion::V1 => {}
            SchemaVersion::V2 | SchemaVersion::V3 => {
                entries.push((
                    KnownKey::Termination.into(),
                    Value::Text(self.finalization.termination.name().to_owned()),
                ));
                entries.push((
                    KnownKey::RetainedArtifacts.into(),
                    retained_artifacts(&self.finalization.cleanup),
                ));
            }
            SchemaVersion::V4
            | SchemaVersion::V5
            | SchemaVersion::V6
            | SchemaVersion::V7
            | SchemaVersion::V8
            | SchemaVersion::V9
            | SchemaVersion::V10
            | SchemaVersion::V11
            | SchemaVersion::V12
            | SchemaVersion::V13
            | SchemaVersion::V14
            | SchemaVersion::V15 => {
                entries.push((
                    KnownKey::Execution.into(),
                    run_execution(&self.finalization.execution),
                ));
                entries.push((
                    KnownKey::Postflight.into(),
                    run_postflight(&self.finalization.postflight),
                ));
                entries.push((
                    KnownKey::Cleanup.into(),
                    run_cleanup(&self.finalization.cleanup),
                ));
                entries.push((
                    KnownKey::Termination.into(),
                    Value::Text(self.finalization.termination.name().to_owned()),
                ));
            }
        }
        let mut tasks: Vec<Value> = Vec::new();
        for outcome in outcomes {
            let mut task = vec![
                (
                    KnownKey::TaskId.into(),
                    Value::Text(wire_task_id(self.schema_version, &outcome.task)),
                ),
                (
                    KnownKey::TaskKind.into(),
                    Value::Text(outcome.task.id().discriminator.name().to_owned()),
                ),
                (
                    KnownKey::State.into(),
                    Value::Text(wire_state(self.schema_version, &outcome.state).to_owned()),
                ),
            ];
            match &outcome.state {
                TerminalState::Failed { failure, .. } => task.push((
                    KnownKey::FailureClass.into(),
                    Value::Text(failure.class().name().to_owned()),
                )),
                TerminalState::Refused { class, .. } => task.push((
                    KnownKey::FailureClass.into(),
                    Value::Text(class.name().to_owned()),
                )),
                TerminalState::NotApplicable { reason } => {
                    if self.schema_version >= SchemaVersion::V10 {
                        task.push((
                            KnownKey::MutationApplicability.into(),
                            mutation_applicability(*reason),
                        ));
                    } else {
                        task.push((KnownKey::MutationEvidence.into(), empty_mutation_evidence()));
                    }
                }
                TerminalState::Passed { .. } | TerminalState::Withheld { .. } => {}
            }
            if let Some(claim) = outcome.state.terminal_coverage_claim() {
                task.push((KnownKey::CoverageClaim.into(), compose_claim(*claim)?));
            }
            if let Some(evidence) = outcome.state.terminal_mutation_evidence() {
                task.push((
                    KnownKey::MutationEvidence.into(),
                    mutation_evidence(evidence),
                ));
            }
            tasks.push(Value::Object(Object::from_known(task)));
        }
        entries.push((KnownKey::Tasks.into(), Value::Array(tasks)));
        Ok(Event(Object::from_known(entries)))
    }
}

/// One Mutation setup refusal retained in the combined evidence.
pub(crate) struct CombinedMutationRefusal<'report> {
    /// Source-authored taskless evidence, when composition succeeded.
    event: Option<&'report str>,
    /// The failure class controlling the combined exit status.
    class: FailureClass,
    /// The actionable refusal detail.
    detail: &'report str,
}

impl<'report> CombinedMutationRefusal<'report> {
    /// Binds one failed Mutation setup to the final workflow evidence.
    pub(crate) const fn new(
        event: Option<&'report str>,
        class: FailureClass,
        detail: &'report str,
    ) -> Self {
        Self {
            event,
            class,
            detail,
        }
    }
}

/// Renders phase documents followed by a workflow summary at schema V14 or
/// newer. Reference/lifetime owners promote their phase and summary to V15;
/// nominal-only standalone documents remain byte-compatible schema V13.
#[expect(
    clippy::too_many_lines,
    reason = "the V14 summary keeps its complete versioned field set together"
)]
pub(crate) fn combined_document(
    coverage: &Run,
    mutation: Option<&Run>,
    skipped_reason: Option<&str>,
    refusal: Option<&CombinedMutationRefusal<'_>>,
) -> Result<String, Error> {
    debug_assert_eq!(
        coverage.summary.mode(),
        Mode::Coverage,
        "the first combined phase must be Coverage"
    );
    debug_assert!(
        mutation.is_none_or(|run| run.summary.mode() == Mode::Mutation),
        "a completed second phase must be Mutation"
    );
    debug_assert_eq!(
        mutation.is_none(),
        skipped_reason.is_some(),
        "exactly one Mutation result or skip reason must exist"
    );

    let mut rendered = coverage.render()?;
    if let Some(run) = mutation {
        rendered.push_str(&run.render()?);
    }
    if let Some(event) = refusal.and_then(|failure| failure.event) {
        rendered.push_str(event);
    }
    let snapshot = coverage.summary.snapshot();
    let mut identity = Encoder::new();
    identity.field("rust-test-isolator/workflow-id");
    identity.field(&coverage.run_id.to_string());
    match mutation {
        Some(run) => identity.field(&run.run_id.to_string()),
        None => identity.field(skipped_reason.unwrap_or("mutation_not_run")),
    };
    let workflow_id = identity.finish();

    let mut phases = vec![workflow_phase(coverage)];
    phases.push(mutation.map_or_else(
        || {
            Value::Object(Object::from_known(vec![
                (KnownKey::Phase.into(), Value::Text("mutation".to_owned())),
                (KnownKey::State.into(), Value::Text("skipped".to_owned())),
                (
                    KnownKey::Reason.into(),
                    Value::Text(skipped_reason.unwrap_or("mutation_not_run").to_owned()),
                ),
            ]))
        },
        workflow_phase,
    ));

    let mut tasks = workflow_tasks(coverage);
    if let Some(run) = mutation {
        tasks.extend(workflow_tasks(run));
    }
    let overall_verdict = if mutation.is_none()
        || coverage.summary.verdict() == AggregateVerdict::Failed
        || mutation.is_some_and(|run| run.summary.verdict() == AggregateVerdict::Failed)
    {
        "failed"
    } else if coverage.summary.verdict() == AggregateVerdict::EmptySelection
        && mutation.is_some_and(|run| run.summary.verdict() == AggregateVerdict::EmptySelection)
    {
        "empty_selection"
    } else {
        "passed"
    };
    let refused_execution = refusal
        .map(|failure| RunExecution::Refused(PhaseFailure::new(failure.class, failure.detail)));
    let execution = refused_execution
        .as_ref()
        .or_else(|| {
            mutation
                .map(|run| &run.finalization.execution)
                .filter(|execution| matches!(execution, RunExecution::Refused(_)))
        })
        .unwrap_or(&coverage.finalization.execution);
    let schema_version = mutation
        .map_or(coverage.schema_version, |run| {
            coverage.schema_version.max(run.schema_version)
        })
        .max(SchemaVersion::V14);
    let event = Event(Object::from_known(vec![
        (
            KnownKey::SchemaVersion.into(),
            Value::Number(schema_version.number()),
        ),
        (
            KnownKey::Event.into(),
            Value::Text("workflow_summary".to_owned()),
        ),
        (
            KnownKey::WorkflowId.into(),
            Value::Text(workflow_id.to_string()),
        ),
        (
            KnownKey::Workflow.into(),
            Value::Text("coverage-mutation".to_owned()),
        ),
        (
            KnownKey::Head.into(),
            Value::Text(snapshot.head().to_string()),
        ),
        (
            KnownKey::Checkout.into(),
            Value::Text(snapshot.checkout().to_string()),
        ),
        (
            KnownKey::CargoExecutionInputs.into(),
            cargo_execution_inputs(snapshot),
        ),
        (
            KnownKey::Selection.into(),
            selection_value(schema_version, &coverage.selection),
        ),
        (
            KnownKey::Jobs.into(),
            Value::Number(u64::from(coverage.options.jobs.get())),
        ),
        (
            KnownKey::FailFast.into(),
            Value::Bool(coverage.options.fail_fast),
        ),
        (KnownKey::Tools.into(), tools(snapshot)),
        (KnownKey::Phases.into(), Value::Array(phases)),
        (
            KnownKey::TaskCount.into(),
            Value::Number(u64::try_from(tasks.len()).unwrap_or(u64::MAX)),
        ),
        (KnownKey::Tasks.into(), Value::Array(tasks)),
        (
            KnownKey::Verdict.into(),
            Value::Text(overall_verdict.to_owned()),
        ),
        (KnownKey::Execution.into(), run_execution(execution)),
        (
            KnownKey::Postflight.into(),
            run_postflight(&coverage.finalization.postflight),
        ),
        (
            KnownKey::Cleanup.into(),
            run_cleanup(&coverage.finalization.cleanup),
        ),
        (
            KnownKey::Termination.into(),
            Value::Text(coverage.finalization.termination.name().to_owned()),
        ),
    ]));
    rendered.push_str(&event.render());
    rendered.push('\n');
    Ok(rendered)
}

/// One ordered phase entry in a combined workflow summary.
fn workflow_phase(run: &Run) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Phase.into(),
            Value::Text(run.summary.mode().name().to_owned()),
        ),
        (KnownKey::State.into(), Value::Text("completed".to_owned())),
        (KnownKey::RunId.into(), Value::Text(run.run_id.to_string())),
        (
            KnownKey::Verdict.into(),
            Value::Text(run.summary.verdict().verdict_name().to_owned()),
        ),
        (
            KnownKey::TaskCount.into(),
            Value::Number(u64::try_from(run.summary.count()).unwrap_or(u64::MAX)),
        ),
    ]))
}

/// Every phase-qualified task in canonical per-phase order.
fn workflow_tasks(run: &Run) -> Vec<Value> {
    run.summary
        .outcomes()
        .map(|outcome| {
            Value::Object(Object::from_known(vec![
                (
                    KnownKey::Phase.into(),
                    Value::Text(run.summary.mode().name().to_owned()),
                ),
                (
                    KnownKey::TaskId.into(),
                    Value::Text(wire_task_id(SchemaVersion::V13, &outcome.task)),
                ),
                (
                    KnownKey::TaskKind.into(),
                    Value::Text(outcome.task.id().discriminator.name().to_owned()),
                ),
                (
                    KnownKey::State.into(),
                    Value::Text(outcome.state.state_name().to_owned()),
                ),
            ]))
        })
        .collect()
}

/// The task-state vocabulary exposed by one schema version.
fn wire_state(schema_version: SchemaVersion, state: &TerminalState) -> &'static str {
    if schema_version < SchemaVersion::V10 && matches!(state, TerminalState::NotApplicable { .. }) {
        "passed"
    } else {
        state.state_name()
    }
}

/// The aggregate-verdict vocabulary exposed by one schema version.
fn wire_verdict(schema_version: SchemaVersion, verdict: AggregateVerdict) -> &'static str {
    if schema_version < SchemaVersion::V10 && verdict == AggregateVerdict::NotApplicable {
        "passed"
    } else {
        verdict.verdict_name()
    }
}

/// One bounded failure before plan construction.
#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive match keeps the closed taskless wire domain visible together"
)]
fn planless_failure(failure: &PlanlessFailure) -> Value {
    let mut entries = match &failure.0 {
        PlanlessFailureKind::Refusal {
            stage,
            class,
            detail,
        } => vec![
            (KnownKey::Kind.into(), Value::Text("refusal".to_owned())),
            (
                KnownKey::Stage.into(),
                Value::Text(stage.stage_name().to_owned()),
            ),
            (
                KnownKey::Cause.into(),
                Value::Text(PlanlessCause::Open.name().to_owned()),
            ),
            (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
            (
                KnownKey::Detail.into(),
                Value::Text(detail.text().to_owned()),
            ),
        ],
        PlanlessFailureKind::ChildRefusal {
            stage,
            request,
            class,
            detail,
            child,
        } => planless_child_refusal(*stage, request, *class, detail, child),
        PlanlessFailureKind::CausalChildRefusal {
            stage,
            children,
            class,
            detail,
        } => planless_causal_child_refusal(*stage, children, *class, detail),
        PlanlessFailureKind::ChildCancellation {
            stage,
            request,
            cause,
            class,
            detail,
            state,
            ..
        } => vec![
            (
                KnownKey::Kind.into(),
                Value::Text("child_cancellation".to_owned()),
            ),
            (
                KnownKey::Stage.into(),
                Value::Text(stage.child_planless_stage().stage_name().to_owned()),
            ),
            (
                KnownKey::Cause.into(),
                Value::Text(PlanlessCause::from(*cause).name().to_owned()),
            ),
            (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
            (
                KnownKey::Detail.into(),
                Value::Text(detail.text().to_owned()),
            ),
            (KnownKey::Request.into(), child_request(request)),
            (KnownKey::State.into(), planless_child_state(state)),
        ],
        PlanlessFailureKind::GitCancellation {
            stage,
            invocation,
            cause,
            class,
            detail,
            state,
        } => planless_git_failure(*stage, invocation, *cause, *class, detail, state),
        PlanlessFailureKind::GitRefusal {
            stage,
            invocation,
            projection,
            request,
            class,
            detail,
            child,
            written_bytes,
        } => vec![
            (KnownKey::Kind.into(), Value::Text("git_refusal".to_owned())),
            (KnownKey::Stage.into(), Value::Text(stage.name().to_owned())),
            (
                KnownKey::Cause.into(),
                Value::Text(PlanlessCause::Open.name().to_owned()),
            ),
            (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
            (
                KnownKey::Detail.into(),
                Value::Text(detail.text().to_owned()),
            ),
            (KnownKey::Invocation.into(), git_invocation(invocation)),
            (
                KnownKey::Projection.into(),
                Value::Text(projection.name().to_owned()),
            ),
            (KnownKey::Request.into(), artifact_request(request)),
            (KnownKey::Child.into(), child_result(child)),
            (KnownKey::WrittenBytes.into(), Value::Number(*written_bytes)),
        ],
        PlanlessFailureKind::GitSourceRefusal {
            stage,
            projection,
            acquisitions,
            class,
            detail,
        } => vec![
            (KnownKey::Kind.into(), Value::Text("git_refusal".to_owned())),
            (KnownKey::Stage.into(), Value::Text(stage.name().to_owned())),
            (
                KnownKey::Cause.into(),
                Value::Text(PlanlessCause::Open.name().to_owned()),
            ),
            (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
            (
                KnownKey::Detail.into(),
                Value::Text(detail.text().to_owned()),
            ),
            (
                KnownKey::Projection.into(),
                Value::Text(projection.name().to_owned()),
            ),
            (
                KnownKey::Acquisitions.into(),
                Value::Array(acquisitions.iter().map(git_acquisition).collect()),
            ),
        ],
        PlanlessFailureKind::CausalGitSourceRefusal {
            stage,
            projection,
            acquisitions,
            class,
            detail,
        } => vec![
            (KnownKey::Kind.into(), Value::Text("git_refusal".to_owned())),
            (KnownKey::Stage.into(), Value::Text(stage.name().to_owned())),
            (
                KnownKey::Cause.into(),
                Value::Text(PlanlessCause::Open.name().to_owned()),
            ),
            (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
            (
                KnownKey::Detail.into(),
                Value::Text(detail.text().to_owned()),
            ),
            (
                KnownKey::Projection.into(),
                Value::Text(projection.name().to_owned()),
            ),
            (
                KnownKey::Acquisitions.into(),
                Value::Array(acquisitions.iter().map(git_source_acquisition).collect()),
            ),
        ],
        PlanlessFailureKind::ListingCancellation {
            listing,
            request,
            cause,
            class,
            detail,
            state,
            aggregate_used_bytes,
        } => vec![
            (
                KnownKey::Kind.into(),
                Value::Text("listing_cancellation".to_owned()),
            ),
            (
                KnownKey::Stage.into(),
                Value::Text(PlanlessStage::MutationListing.stage_name().to_owned()),
            ),
            (
                KnownKey::Cause.into(),
                Value::Text(PlanlessCause::from(*cause).name().to_owned()),
            ),
            (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
            (
                KnownKey::Detail.into(),
                Value::Text(detail.text().to_owned()),
            ),
            (KnownKey::Listing.into(), listing_kind(*listing)),
            (KnownKey::Request.into(), artifact_request(request)),
            (KnownKey::State.into(), planless_listing_state(state)),
            (
                KnownKey::AggregateUsedBytes.into(),
                Value::Number(*aggregate_used_bytes),
            ),
        ],
        PlanlessFailureKind::ListingRefusal {
            listing,
            request,
            class,
            detail,
            child,
            written_bytes,
        } => vec![
            (
                KnownKey::Kind.into(),
                Value::Text("listing_refusal".to_owned()),
            ),
            (
                KnownKey::Stage.into(),
                Value::Text(PlanlessStage::MutationListing.stage_name().to_owned()),
            ),
            (
                KnownKey::Cause.into(),
                Value::Text(PlanlessCause::Open.name().to_owned()),
            ),
            (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
            (
                KnownKey::Detail.into(),
                Value::Text(detail.text().to_owned()),
            ),
            (KnownKey::Listing.into(), listing_kind(*listing)),
            (KnownKey::Request.into(), artifact_request(request)),
            (KnownKey::Child.into(), child_result(child)),
            (KnownKey::WrittenBytes.into(), Value::Number(*written_bytes)),
        ],
    };
    if let PlanlessFailureKind::ChildCancellation { prior_children, .. } = &failure.0
        && !prior_children.is_empty()
    {
        entries.push((
            KnownKey::Children.into(),
            Value::Array(
                prior_children
                    .iter()
                    .map(|completed| {
                        Value::Object(Object::from_known(vec![
                            (KnownKey::Request.into(), child_request(&completed.request)),
                            (KnownKey::Child.into(), child_result(&completed.child)),
                        ]))
                    })
                    .collect(),
            ),
        ));
    }
    Value::Object(Object::from_known(entries))
}

/// Renders one completed pre-plan child whose later projection refused.
fn planless_child_refusal(
    stage: PlanlessChildStage,
    request: &ChildRequest,
    class: FailureClass,
    detail: &Diagnostic,
    child: &ChildResult,
) -> Vec<(Key, Value)> {
    vec![
        (
            KnownKey::Kind.into(),
            Value::Text("child_refusal".to_owned()),
        ),
        (
            KnownKey::Stage.into(),
            Value::Text(stage.child_planless_stage().stage_name().to_owned()),
        ),
        (
            KnownKey::Cause.into(),
            Value::Text(PlanlessCause::Open.name().to_owned()),
        ),
        (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
        (
            KnownKey::Detail.into(),
            Value::Text(detail.text().to_owned()),
        ),
        (KnownKey::Request.into(), child_request(request)),
        (KnownKey::Child.into(), child_result(child)),
    ]
}

/// Renders every completed pre-plan child whose joint projection refused.
fn planless_causal_child_refusal(
    stage: PlanlessChildStage,
    children: &PlanlessCompletedChildren,
    class: FailureClass,
    detail: &Diagnostic,
) -> Vec<(Key, Value)> {
    vec![
        (
            KnownKey::Kind.into(),
            Value::Text("child_refusal".to_owned()),
        ),
        (
            KnownKey::Stage.into(),
            Value::Text(stage.child_planless_stage().stage_name().to_owned()),
        ),
        (
            KnownKey::Cause.into(),
            Value::Text(PlanlessCause::Open.name().to_owned()),
        ),
        (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
        (
            KnownKey::Detail.into(),
            Value::Text(detail.text().to_owned()),
        ),
        (
            KnownKey::Children.into(),
            Value::Array(
                children
                    .iter()
                    .map(|completed| {
                        Value::Object(Object::from_known(vec![
                            (KnownKey::Request.into(), child_request(&completed.request)),
                            (KnownKey::Child.into(), child_result(&completed.child)),
                        ]))
                    })
                    .collect(),
            ),
        ),
    ]
}

/// One capability-free Git cancellation presentation.
fn planless_git_failure(
    stage: PlanlessGitStage,
    invocation: &GitInvocationPresentation,
    cause: PlanlessCancellationCause,
    class: FailureClass,
    detail: &Diagnostic,
    lifecycle: &PlanlessGitState,
) -> Vec<(Key, Value)> {
    vec![
        (
            KnownKey::Kind.into(),
            Value::Text("git_cancellation".to_owned()),
        ),
        (KnownKey::Stage.into(), Value::Text(stage.name().to_owned())),
        (
            KnownKey::Cause.into(),
            Value::Text(PlanlessCause::from(cause).name().to_owned()),
        ),
        (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
        (
            KnownKey::Detail.into(),
            Value::Text(detail.text().to_owned()),
        ),
        (KnownKey::Invocation.into(), git_invocation(invocation)),
        (KnownKey::State.into(), planless_git_state(lifecycle)),
    ]
}

/// One exact process request without execution authority.
fn child_request(request: &ChildRequest) -> Value {
    let environment = request
        .environment
        .iter()
        .map(|(name, value)| {
            Value::Object(Object::from_known(vec![
                (KnownKey::Name.into(), Value::Text(name.clone())),
                (KnownKey::Value.into(), Value::Text(value.clone())),
            ]))
        })
        .collect();
    let stdout_capture = match request.stdout_capture {
        StdoutCapture::Diagnostic => "diagnostic",
        StdoutCapture::Structured => "structured",
    };
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Program.into(),
            Value::Text(request.program.clone()),
        ),
        (
            KnownKey::Arguments.into(),
            Value::Array(
                request
                    .arguments
                    .iter()
                    .map(|argument| Value::Text(argument.clone()))
                    .collect(),
            ),
        ),
        (
            KnownKey::Directory.into(),
            Value::Text(request.directory.to_string_lossy().into_owned()),
        ),
        (KnownKey::Environment.into(), Value::Array(environment)),
        (
            KnownKey::StdoutCapture.into(),
            Value::Text(stdout_capture.to_owned()),
        ),
    ]))
}

/// One generated artifact request without root, descriptor, or budget authority.
fn artifact_request(request: &ArtifactRequestPresentation) -> Value {
    Value::Object(Object::from_known(vec![
        (KnownKey::Child.into(), child_request(&request.child)),
        (
            KnownKey::Output.into(),
            Value::Text(request.output.to_string()),
        ),
        (
            KnownKey::LimitBytes.into(),
            Value::Number(request.limit.get()),
        ),
    ]))
}

/// One exact successful source acquisition without runner authority.
fn git_acquisition(acquisition: &GitAcquisitionPresentation) -> Value {
    Value::Object(Object::from_known(vec![
        (KnownKey::File.into(), Value::Text(acquisition.file.clone())),
        (
            KnownKey::State.into(),
            Value::Text(acquisition.state.name().to_owned()),
        ),
        (
            KnownKey::Invocation.into(),
            git_invocation(&acquisition.invocation),
        ),
        (
            KnownKey::Request.into(),
            artifact_request(&acquisition.request),
        ),
        (KnownKey::Child.into(), child_result(&acquisition.child)),
        (
            KnownKey::WrittenBytes.into(),
            Value::Number(acquisition.written_bytes),
        ),
    ]))
}

/// One exact successful source acquisition retaining every causal Git call.
fn git_source_acquisition(acquisition: &GitSourceAcquisitionPresentation) -> Value {
    Value::Object(Object::from_known(vec![
        (KnownKey::File.into(), Value::Text(acquisition.file.clone())),
        (
            KnownKey::State.into(),
            Value::Text(acquisition.state.name().to_owned()),
        ),
        (
            KnownKey::Calls.into(),
            Value::Array(acquisition.calls().map(git_call).collect()),
        ),
    ]))
}

/// One exact successful Git call without runner authority.
fn git_call(call: &GitCallPresentation) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Invocation.into(),
            git_invocation(&call.invocation),
        ),
        (KnownKey::Request.into(), artifact_request(&call.request)),
        (KnownKey::Child.into(), child_result(&call.child)),
        (
            KnownKey::WrittenBytes.into(),
            Value::Number(call.written_bytes),
        ),
    ]))
}

/// One logical Git invocation without runner or process authority.
fn git_invocation(invocation: &GitInvocationPresentation) -> Value {
    let entries = match invocation {
        GitInvocationPresentation::Repository { arguments } => vec![
            (KnownKey::Kind.into(), Value::Text("repository".to_owned())),
            (
                KnownKey::Arguments.into(),
                Value::Array(arguments.iter().cloned().map(Value::Text).collect()),
            ),
        ],
        GitInvocationPresentation::Indexed {
            index_file,
            arguments,
        } => vec![
            (KnownKey::Kind.into(), Value::Text("indexed".to_owned())),
            (
                KnownKey::IndexFile.into(),
                Value::Text(index_file.to_string_lossy().into_owned()),
            ),
            (
                KnownKey::Arguments.into(),
                Value::Array(arguments.iter().cloned().map(Value::Text).collect()),
            ),
        ],
    };
    Value::Object(Object::from_known(entries))
}

/// One exact Git cancellation state stripped of affine capabilities.
fn planless_git_state(state: &PlanlessGitState) -> Value {
    let entries = match state {
        PlanlessGitState::BoundaryBeforeStart => vec![(
            KnownKey::Kind.into(),
            Value::Text("boundary_before_start".to_owned()),
        )],
        PlanlessGitState::ProcessBeforeStart {
            request,
            aggregate_used_bytes,
        } => vec![
            (
                KnownKey::Kind.into(),
                Value::Text("process_before_start".to_owned()),
            ),
            (KnownKey::Request.into(), artifact_request(request)),
            (
                KnownKey::AggregateUsedBytes.into(),
                Value::Number(*aggregate_used_bytes),
            ),
        ],
        PlanlessGitState::ProcessStartedAndReaped {
            request,
            child,
            written_bytes,
            aggregate_used_bytes,
        } => vec![
            (
                KnownKey::Kind.into(),
                Value::Text("process_started_and_reaped".to_owned()),
            ),
            (KnownKey::Request.into(), artifact_request(request)),
            (KnownKey::Child.into(), child_result(child)),
            (KnownKey::WrittenBytes.into(), Value::Number(*written_bytes)),
            (
                KnownKey::AggregateUsedBytes.into(),
                Value::Number(*aggregate_used_bytes),
            ),
        ],
    };
    Value::Object(Object::from_known(entries))
}

/// One listing-kind presentation.
fn listing_kind(kind: ListingKindPresentation) -> Value {
    let entries = match kind {
        ListingKindPresentation::Initial => {
            vec![(KnownKey::Kind.into(), Value::Text("initial".to_owned()))]
        }
        ListingKindPresentation::Global => {
            vec![(KnownKey::Kind.into(), Value::Text("global".to_owned()))]
        }
        ListingKindPresentation::Target { index } => vec![
            (KnownKey::Kind.into(), Value::Text("target".to_owned())),
            (KnownKey::TargetIndex.into(), Value::Number(index)),
        ],
    };
    Value::Object(Object::from_known(entries))
}

/// One ordinary child cancellation state.
fn planless_child_state(state: &PlanlessChildState) -> Value {
    let entries = match state {
        PlanlessChildState::BeforeStart => {
            vec![(
                KnownKey::Kind.into(),
                Value::Text("before_start".to_owned()),
            )]
        }
        PlanlessChildState::StartedAndReaped { child } => vec![
            (
                KnownKey::Kind.into(),
                Value::Text("started_and_reaped".to_owned()),
            ),
            (KnownKey::Child.into(), child_result(child)),
        ],
    };
    Value::Object(Object::from_known(entries))
}

/// One artifact listing cancellation state.
fn planless_listing_state(state: &PlanlessListingState) -> Value {
    let entries = match state {
        PlanlessListingState::BeforeStart => {
            vec![(
                KnownKey::Kind.into(),
                Value::Text("before_start".to_owned()),
            )]
        }
        PlanlessListingState::StartedAndReaped {
            child,
            written_bytes,
        } => vec![
            (
                KnownKey::Kind.into(),
                Value::Text("started_and_reaped".to_owned()),
            ),
            (KnownKey::Child.into(), child_result(child)),
            (KnownKey::WrittenBytes.into(), Value::Number(*written_bytes)),
        ],
    };
    Value::Object(Object::from_known(entries))
}

/// One reaped child's bounded presentation.
fn child_result(child: &ChildResult) -> Value {
    let completion = match child.completion {
        Completion::Succeeded => Value::Object(Object::from_known(vec![(
            KnownKey::Kind.into(),
            Value::Text("succeeded".to_owned()),
        )])),
        Completion::Failed { exit } => Value::Object(Object::from_known(vec![
            (KnownKey::Kind.into(), Value::Text("failed".to_owned())),
            (KnownKey::Exit.into(), Value::Text(exit.to_string())),
        ])),
    };
    Value::Object(Object::from_known(vec![
        (KnownKey::Completion.into(), completion),
        (
            KnownKey::Stdout.into(),
            captured(child.observation.stdout()),
        ),
        (
            KnownKey::Stderr.into(),
            captured(child.observation.stderr()),
        ),
    ]))
}

/// The pinned tool versions, as an array because a tool name is not
/// a valid object key.
fn tools(snapshot: &RepositorySnapshot) -> Value {
    let mut pins: Vec<Value> = Vec::new();
    for (tool, version) in snapshot.tool_versions().pins() {
        let mut fields = vec![
            (KnownKey::Name.into(), Value::Text(tool.name().to_owned())),
            (KnownKey::Version.into(), Value::Text(version.to_string())),
        ];
        if let Some(probe) = snapshot.tool_versions().exact(tool) {
            fields.push((KnownKey::Exact.into(), Value::Bool(true)));
            fields.push((
                KnownKey::ReportedName.into(),
                Value::Text(probe.reported_name().to_owned()),
            ));
            if let Some(build) = probe.build() {
                fields.push((KnownKey::Build.into(), Value::Text(build.to_owned())));
            }
        }
        pins.push(Value::Object(Object::from_known(fields)));
    }
    Value::Array(pins)
}

/// Non-secret identities for every captured Cargo execution input.
fn cargo_execution_inputs(snapshot: &RepositorySnapshot) -> Value {
    let inputs = snapshot.cargo_execution_inputs();
    Value::Object(Object::from_known(vec![
        (
            KnownKey::ConfigurationGraph.into(),
            Value::Text(inputs.configuration_graph().to_string()),
        ),
        (
            KnownKey::SourceLock.into(),
            Value::Text(inputs.source_lock().to_string()),
        ),
        (
            KnownKey::InheritedEnvironment.into(),
            Value::Text(inputs.inherited_environment().to_string()),
        ),
    ]))
}

/// One target function's structured evidence.
fn target_detail(schema_version: SchemaVersion, target: &TargetFunction) -> Value {
    function_detail(schema_version, target.id(), target.visibility())
}

/// One inventoried function definition's structured evidence.
fn function_detail(
    schema_version: SchemaVersion,
    identity: &FunctionId,
    visibility: Visibility,
) -> Value {
    let mut entries = vec![
        (
            KnownKey::Package.into(),
            Value::Text(identity.key.target.package.to_string()),
        ),
        (
            KnownKey::CargoTarget.into(),
            Value::Text(identity.key.target.name.to_string()),
        ),
        (
            KnownKey::TargetKind.into(),
            Value::Text(identity.key.target.kind.name().to_owned()),
        ),
        (
            KnownKey::ModulePath.into(),
            Value::Text(identity.key.module_path.to_string()),
        ),
        (
            KnownKey::FunctionKind.into(),
            Value::Text(identity.key.kind().name().to_owned()),
        ),
        (
            KnownKey::Visibility.into(),
            Value::Text(visibility.name().to_owned()),
        ),
        (
            KnownKey::File.into(),
            Value::Text(identity.file.to_string()),
        ),
        (
            KnownKey::SpanStart.into(),
            Value::Number(u64::from(identity.span.start())),
        ),
        (
            KnownKey::SpanEnd.into(),
            Value::Number(u64::from(identity.span.end())),
        ),
    ];
    if schema_version >= SchemaVersion::V7 {
        entries.extend([
            (
                KnownKey::Name.into(),
                Value::Text(identity.key.name.to_string()),
            ),
            (
                KnownKey::Owner.into(),
                owner(schema_version, &identity.key.owner),
            ),
        ]);
    }
    Value::Object(Object::from_known(entries))
}

/// The closed schema-V9-and-later target-selection object.
fn selection_value(schema_version: SchemaVersion, selection: &RunSelection) -> Value {
    let mut entries = vec![(
        KnownKey::Kind.into(),
        Value::Text(selection.name().to_owned()),
    )];
    match selection {
        RunSelection::AllFunctions { selected, excluded } => {
            entries.extend(all_function_selection_fields(
                schema_version,
                selected,
                excluded,
            ));
        }
        RunSelection::Change { .. }
        | RunSelection::Functions { .. }
        | RunSelection::ChangedFunctions { .. } => entries.push((
            KnownKey::Queries.into(),
            Value::Array(
                selection
                    .functions_slice()
                    .iter()
                    .map(|function| {
                        Value::Object(Object::from_known(vec![
                            (
                                KnownKey::Original.into(),
                                Value::Text(function.query.clone()),
                            ),
                            (
                                KnownKey::Target.into(),
                                target_detail(schema_version, &function.target),
                            ),
                            (
                                KnownKey::Disposition.into(),
                                Value::Text(function.disposition.name().to_owned()),
                            ),
                        ]))
                    })
                    .collect(),
            ),
        )),
    }
    if let Some(selector) = selection.selector() {
        let mut normalized = vec![(
            KnownKey::Kind.into(),
            Value::Text(selector.kind().name().to_owned()),
        )];
        if let SelectorKind::BaseToHead { start } = selector.kind() {
            normalized.push((KnownKey::Start.into(), Value::Text(start.text().to_owned())));
        }
        entries.push((
            KnownKey::Selector.into(),
            Value::Object(Object::from_known(vec![
                (
                    KnownKey::Original.into(),
                    Value::Text(selector.original().to_owned()),
                ),
                (
                    KnownKey::Normalized.into(),
                    Value::Object(Object::from_known(normalized)),
                ),
            ])),
        ));
    }
    Value::Object(Object::from_known(entries))
}

/// The exhaustive selected and excluded function arrays.
fn all_function_selection_fields(
    schema_version: SchemaVersion,
    selected: &[TargetFunction],
    exclusions: &[ExcludedFunction],
) -> [(Key, Value); 2] {
    let functions = Value::Array(
        selected
            .iter()
            .map(|target| {
                Value::Object(Object::from_known(vec![
                    (
                        KnownKey::Disposition.into(),
                        Value::Text("selected".to_owned()),
                    ),
                    (
                        KnownKey::Target.into(),
                        target_detail(schema_version, target),
                    ),
                ]))
            })
            .collect(),
    );
    let excluded_values = Value::Array(
        exclusions
            .iter()
            .map(|exclusion| {
                let function = &exclusion.function;
                let mut fields = vec![
                    (
                        KnownKey::Disposition.into(),
                        Value::Text("excluded".to_owned()),
                    ),
                    (
                        KnownKey::Reason.into(),
                        Value::Text("cfg-inactive".to_owned()),
                    ),
                    (
                        KnownKey::Target.into(),
                        function_detail(schema_version, &function.id, function.visibility),
                    ),
                ];
                fields.push((
                    KnownKey::Predicate.into(),
                    Value::Text(exclusion.predicate.text().to_owned()),
                ));
                Value::Object(Object::from_known(fields))
            })
            .collect(),
    );
    [
        (KnownKey::Functions.into(), functions),
        (KnownKey::Exclusions.into(), excluded_values),
    ]
}

/// One function owner's closed structured evidence.
fn owner(schema_version: SchemaVersion, owner: &Owner) -> Value {
    let fields = match owner {
        Owner::Free => vec![(KnownKey::Kind.into(), Value::Text("free".to_owned()))],
        Owner::Inherent { type_path } => vec![
            (KnownKey::Kind.into(), Value::Text("inherent".to_owned())),
            (
                KnownKey::TypePath.into(),
                Value::Text(type_path.to_string()),
            ),
        ],
        Owner::Trait {
            trait_path,
            type_path,
        } => vec![
            (KnownKey::Kind.into(), Value::Text("trait".to_owned())),
            (
                KnownKey::TraitPath.into(),
                Value::Text(wire_trait_path(schema_version, trait_path)),
            ),
            (
                KnownKey::TypePath.into(),
                Value::Text(type_path.to_string()),
            ),
        ],
    };
    Value::Object(Object::from_known(fields))
}

/// One trait path under the selected wire schema.
fn wire_trait_path(schema_version: SchemaVersion, trait_path: &TraitPath) -> String {
    let full_trait_path = trait_path.to_string();
    if schema_version >= SchemaVersion::V11 {
        full_trait_path
    } else {
        full_trait_path.split_once('<').map_or_else(
            || full_trait_path.clone(),
            |(base, _arguments)| base.to_owned(),
        )
    }
}

/// One target display under the selected wire schema.
fn wire_target(schema_version: SchemaVersion, key: &FunctionKey) -> String {
    let mut rendered = if key.module_path.is_root() {
        String::new()
    } else {
        format!("{}::", key.module_path)
    };
    match &key.owner {
        Owner::Free => {}
        Owner::Inherent { type_path } => {
            write!(&mut rendered, "{type_path}::").unwrap_or_default();
        }
        Owner::Trait {
            trait_path,
            type_path,
        } => {
            write!(
                &mut rendered,
                "<{} for {type_path}>::",
                wire_trait_path(schema_version, trait_path)
            )
            .unwrap_or_default();
        }
    }
    rendered.push_str(key.name.text());
    rendered
}

/// One task display under the selected wire schema.
fn wire_task_id(schema_version: SchemaVersion, task: &Task) -> String {
    format!(
        "{}#{}",
        wire_target(schema_version, &task.id().target),
        task.id().discriminator.name()
    )
}

/// One task scope's contract evidence.
fn contracts(schema_version: SchemaVersion, scope: &TaskScope) -> Value {
    let mut sets: Vec<Value> = Vec::new();
    match scope {
        TaskScope::TestUnitAndProperty { unit, property } => {
            sets.push(contract_set(schema_version, unit));
            sets.push(contract_set(schema_version, property));
        }
        TaskScope::TestUnit { unit }
        | TaskScope::CoverageUnit { unit }
        | TaskScope::MutationUnit { unit } => {
            sets.push(contract_set(schema_version, unit));
        }
        TaskScope::CoverageProperty { property } | TaskScope::MutationProperty { property } => {
            sets.push(contract_set(schema_version, property));
        }
    }
    Value::Array(sets)
}

/// One contract set under the selected wire schema.
fn contract_set<Class>(schema_version: SchemaVersion, set: &ContractSet<Class>) -> Value
where
    Class: ClassTag,
{
    let prefix = if schema_version >= SchemaVersion::V11 {
        set.scope()
    } else {
        set.legacy_scope()
    };
    contract(set.class().name(), &prefix, set.count())
}

/// One contract set's evidence.
fn contract(class: &str, prefix: &str, count: usize) -> Value {
    Value::Object(Object::from_known(vec![
        (KnownKey::Class.into(), Value::Text(class.to_owned())),
        (KnownKey::Prefix.into(), Value::Text(prefix.to_owned())),
        (
            KnownKey::TestCount.into(),
            Value::Number(u64::try_from(count).unwrap_or(u64::MAX)),
        ),
    ]))
}

/// One bounded child result's evidence.
fn observed(observation: &Observation) -> Value {
    Value::Object(Object::from_known(vec![
        (KnownKey::Stdout.into(), captured(observation.stdout())),
        (KnownKey::Stderr.into(), captured(observation.stderr())),
    ]))
}

/// One coverage verdict's exact claim boundary.
fn coverage_claim(claim: CoverageClaim) -> Result<Value, Error> {
    coverage_claim_with(claim, |count| evidence_integer(count, count))
}

/// Composes one claim with an injectable integer boundary.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "tests also call the isolated integer-conversion boundary"
    )
)]
fn coverage_claim_with(
    claim: CoverageClaim,
    convert: fn(usize) -> Result<u64, Error>,
) -> Result<Value, Error> {
    let count = claim.generated_function_count().get();
    let generated_function_count = convert(count)?;
    Ok(Value::Object(Object::from_known(vec![
        (KnownKey::Kind.into(), Value::Text(claim.kind().to_owned())),
        (
            KnownKey::Boundary.into(),
            Value::Text(claim.boundary().to_owned()),
        ),
        (
            KnownKey::GeneratedFunctionCount.into(),
            Value::Number(generated_function_count),
        ),
    ])))
}

/// Converts one count into the evidence carrier without truncation.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "tests instantiate the conversion with a wider refusal carrier"
    )
)]
#[inline]
fn evidence_integer<Count>(count: Count, value: usize) -> Result<u64, Error>
where
    Count: TryInto<u64>,
{
    count.try_into().map_err(|_error| Error::IntegerOutOfRange {
        domain: "generated function count",
        value,
    })
}

/// One proven reason that mutation execution did not apply.
fn mutation_applicability(reason: MutationApplicability) -> Value {
    let (wire_reason, candidate_count) = match reason {
        MutationApplicability::NoGeneratedMutants => ("no_generated_mutants", 0),
    };
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Status.into(),
            Value::Text("not_applicable".to_owned()),
        ),
        (KnownKey::Reason.into(), Value::Text(wire_reason.to_owned())),
        (
            KnownKey::CandidateCount.into(),
            Value::Number(candidate_count),
        ),
    ]))
}

/// The schema-V1-through-V9 projection of proven candidate absence.
fn empty_mutation_evidence() -> Value {
    mutation_evidence(&MutationEvidence::new(Vec::new(), Vec::new()))
}

/// One mutation verdict's complete non-gating evidence.
fn mutation_evidence(evidence: &MutationEvidence) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Caught.into(),
            mutation_candidates(evidence.caught()),
        ),
        (
            KnownKey::Unviable.into(),
            mutation_candidates(evidence.unviable()),
        ),
    ]))
}

/// One named mutation outcome set with its exact structured items.
fn mutation_candidates(candidates: &[MutationCandidate]) -> Value {
    let count = u64::try_from(candidates.len()).unwrap_or(u64::MAX);
    let items = candidates.iter().map(mutation_candidate).collect();
    Value::Object(Object::from_known(vec![
        (KnownKey::Count.into(), Value::Number(count)),
        (KnownKey::Items.into(), Value::Array(items)),
    ]))
}

/// One bounded capture's evidence.
fn captured(capture: &Capture) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Retained.into(),
            Value::Text(capture.retained().to_owned()),
        ),
        (
            KnownKey::TotalBytes.into(),
            Value::Number(capture.total_bytes()),
        ),
        (
            KnownKey::Truncated.into(),
            Value::Bool(capture.is_truncated()),
        ),
    ]))
}

/// One task failure's evidence.
fn failed(failure: &TaskFailure) -> Value {
    Value::Object(Object::from_known(failure_entries(failure)))
}

/// One task failure's schema-dependent evidence.
fn task_failure(
    schema_version: SchemaVersion,
    failure: &TaskFailure,
    observation: &Observation,
    task: &Task,
    snapshot: &RepositorySnapshot,
) -> Value {
    if schema_version < SchemaVersion::V6 {
        return failed(failure);
    }

    let mut entries = failure_entries(failure);
    entries.extend([
        (
            KnownKey::Checked.into(),
            Value::Text(failure_checked(failure).to_owned()),
        ),
        (KnownKey::Found.into(), Value::Text(failure_found(failure))),
        (
            KnownKey::Target.into(),
            Value::Text(wire_target(schema_version, &task.id().target)),
        ),
        (
            KnownKey::TaskKind.into(),
            Value::Text(task.id().discriminator.name().to_owned()),
        ),
        (
            KnownKey::Command.into(),
            external_command(observation.command()),
        ),
        (KnownKey::Tools.into(), tools(snapshot)),
        (
            KnownKey::Remedy.into(),
            Value::Text(failure_remedy(failure).to_owned()),
        ),
    ]);
    if schema_version >= SchemaVersion::V7 {
        entries.extend([
            (
                KnownKey::TargetDetail.into(),
                target_detail(schema_version, task.target()),
            ),
            (
                KnownKey::Contracts.into(),
                contracts(schema_version, task.scope()),
            ),
        ]);
    }
    Value::Object(Object::from_known(entries))
}

/// One task refusal's schema-dependent evidence.
fn task_refusal(
    schema_version: SchemaVersion,
    class: FailureClass,
    detail: &Diagnostic,
    task: &Task,
    snapshot: &RepositorySnapshot,
) -> Value {
    if schema_version < SchemaVersion::V6 {
        return refused(class, detail);
    }

    let mut entries = refusal_entries(class, detail);
    entries.extend([
        (
            KnownKey::Checked.into(),
            Value::Text("the task runner reached an observable child result".to_owned()),
        ),
        (
            KnownKey::Found.into(),
            Value::Text(detail.text().to_owned()),
        ),
        (
            KnownKey::Target.into(),
            Value::Text(wire_target(schema_version, &task.id().target)),
        ),
        (
            KnownKey::TaskKind.into(),
            Value::Text(task.id().discriminator.name().to_owned()),
        ),
        (KnownKey::Command.into(), external_command(None)),
        (KnownKey::Tools.into(), tools(snapshot)),
        (
            KnownKey::Remedy.into(),
            Value::Text(
                "restore the pinned runner and task preconditions, then rerun this exact task"
                    .to_owned(),
            ),
        ),
    ]);
    if schema_version >= SchemaVersion::V7 {
        entries.extend([
            (
                KnownKey::TargetDetail.into(),
                target_detail(schema_version, task.target()),
            ),
            (
                KnownKey::Contracts.into(),
                contracts(schema_version, task.scope()),
            ),
        ]);
    }
    Value::Object(Object::from_known(entries))
}

/// The fields shared by every schema version of one task failure.
fn failure_entries(failure: &TaskFailure) -> Vec<(Key, Value)> {
    let mut entries = vec![
        (
            KnownKey::Class.into(),
            Value::Text(failure.class().name().to_owned()),
        ),
        (
            KnownKey::Kind.into(),
            Value::Text(failure.name().to_owned()),
        ),
    ];
    match failure {
        TaskFailure::ChildExit { exit } => {
            entries.push((KnownKey::Exit.into(), Value::Text(exit.to_string())));
        }
        TaskFailure::SkippedRequiredTests { count } => {
            entries.push((
                KnownKey::Count.into(),
                Value::Number(u64::from(count.get())),
            ));
        }
        TaskFailure::MutationFailures { findings } => {
            let item_count = findings.iter().count();
            let count = u64::try_from(item_count).unwrap_or(u64::MAX);
            entries.push((KnownKey::Count.into(), Value::Number(count)));
            entries.push((KnownKey::Items.into(), mutation_failures(findings)));
        }
        TaskFailure::UncoveredItems { findings } => {
            entries.push((
                KnownKey::Count.into(),
                Value::Number(u64::try_from(findings.iter().count()).unwrap_or(u64::MAX)),
            ));
            entries.push((KnownKey::Items.into(), uncovered_items(findings)));
        }
        TaskFailure::RunnerFailure { detail, .. } => {
            entries.push((
                KnownKey::Detail.into(),
                Value::Text(detail.text().to_owned()),
            ));
        }
        TaskFailure::ZeroTestsSelected => {}
    }
    entries
}

/// One task refusal that reached no child observation.
fn refused(class: FailureClass, detail: &Diagnostic) -> Value {
    Value::Object(Object::from_known(refusal_entries(class, detail)))
}

/// The fields shared by every schema version of one task refusal.
fn refusal_entries(class: FailureClass, detail: &Diagnostic) -> Vec<(Key, Value)> {
    vec![
        (KnownKey::Class.into(), Value::Text(class.name().to_owned())),
        (
            KnownKey::Detail.into(),
            Value::Text(detail.text().to_owned()),
        ),
        (
            KnownKey::Kind.into(),
            Value::Text("runner-failure".to_owned()),
        ),
    ]
}

/// The precise invariant checked by one task-failure kind.
const fn failure_checked(failure: &TaskFailure) -> &'static str {
    match failure {
        TaskFailure::ChildExit { .. } => {
            "the selected external verification command completed successfully"
        }
        TaskFailure::ZeroTestsSelected => {
            "the exact task selection contained at least one runnable test"
        }
        TaskFailure::SkippedRequiredTests { .. } => "every required selected test executed",
        TaskFailure::RunnerFailure { .. } => {
            "the pinned task runner produced a supported complete result"
        }
        TaskFailure::UncoveredItems { .. } => "every required target coverage item executed",
        TaskFailure::MutationFailures { .. } => {
            "every planned mutant satisfied the task-class policy"
        }
    }
}

/// The observed fact that violated one task invariant.
fn failure_found(failure: &TaskFailure) -> String {
    match failure {
        TaskFailure::ChildExit { exit } => exit.to_string(),
        TaskFailure::ZeroTestsSelected => "zero selected tests".to_owned(),
        TaskFailure::SkippedRequiredTests { count } => {
            format!("{} required selected tests were skipped", count.get())
        }
        TaskFailure::RunnerFailure { detail, .. } => detail.text().to_owned(),
        TaskFailure::UncoveredItems { findings } => format!(
            "{} required coverage items were uncovered",
            findings.iter().count()
        ),
        TaskFailure::MutationFailures { findings } => format!(
            "{} planned mutants violated the task-class policy",
            findings.iter().count()
        ),
    }
}

/// The next useful corrective action for one task-failure kind.
const fn failure_remedy(failure: &TaskFailure) -> &'static str {
    match failure {
        TaskFailure::ChildExit { .. } => {
            "inspect the bounded observation, repair the selected tests or invocation, and rerun this exact task"
        }
        TaskFailure::ZeroTestsSelected => {
            "repair the exact contract mapping so this task selects at least one runnable test"
        }
        TaskFailure::SkippedRequiredTests { .. } => {
            "remove the skip or ignore condition so every required selected test executes"
        }
        TaskFailure::RunnerFailure { .. } => {
            "restore the pinned runner, configuration, and supported result shape, then rerun this exact task"
        }
        TaskFailure::UncoveredItems { .. } => {
            "add or narrow tests until every reported target coverage item executes"
        }
        TaskFailure::MutationFailures { .. } => {
            "strengthen this task class until it catches every reported planned mutant"
        }
    }
}

/// One exact attempted command, or an honest statement that no command was
/// observed at the process boundary.
fn external_command(command: Option<&ExternalCommand>) -> Value {
    let fields = command.map_or_else(
        || {
            vec![(
                KnownKey::State.into(),
                Value::Text("not-observed".to_owned()),
            )]
        },
        |observed| {
            vec![
                (
                    KnownKey::Arguments.into(),
                    Value::Array(
                        observed
                            .arguments()
                            .iter()
                            .cloned()
                            .map(Value::Text)
                            .collect(),
                    ),
                ),
                (
                    KnownKey::Program.into(),
                    Value::Text(observed.program().to_owned()),
                ),
                (KnownKey::State.into(), Value::Text("attempted".to_owned())),
            ]
        },
    );
    Value::Object(Object::from_known(fields))
}

/// Every cleanup-proven retained artifact in canonical order.
fn retained_artifacts(cleanup: &RunCleanup) -> Value {
    let paths = match cleanup {
        RunCleanup::Retained(paths) => paths
            .iter()
            .map(|path| Value::Text(path.to_string()))
            .collect(),
        RunCleanup::Removed | RunCleanup::Unverified(_) => Vec::new(),
    };
    Value::Array(paths)
}

/// One bounded run-phase failure object.
fn phase_failure(failure: &PhaseFailure) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Class.into(),
            Value::Text(failure.class.name().to_owned()),
        ),
        (
            KnownKey::Detail.into(),
            Value::Text(failure.detail.text().to_owned()),
        ),
    ]))
}

/// The V4 execution-phase object.
fn run_execution(execution: &RunExecution) -> Value {
    let entries = match execution {
        RunExecution::Completed => {
            vec![(KnownKey::State.into(), Value::Text("completed".to_owned()))]
        }
        RunExecution::Refused(failure) => vec![
            (KnownKey::State.into(), Value::Text("refused".to_owned())),
            (KnownKey::Failure.into(), phase_failure(failure)),
        ],
    };
    Value::Object(Object::from_known(entries))
}

/// The V4 postflight-phase object.
fn run_postflight(postflight: &RunPostflight) -> Value {
    let entries = match postflight {
        RunPostflight::Stable => vec![(KnownKey::State.into(), Value::Text("stable".to_owned()))],
        RunPostflight::Refused(failure) => vec![
            (KnownKey::State.into(), Value::Text("refused".to_owned())),
            (KnownKey::Failure.into(), phase_failure(failure)),
        ],
    };
    Value::Object(Object::from_known(entries))
}

/// The V4 cleanup-phase object.
fn run_cleanup(cleanup: &RunCleanup) -> Value {
    let entries = match cleanup {
        RunCleanup::Removed => vec![(KnownKey::State.into(), Value::Text("removed".to_owned()))],
        RunCleanup::Retained(_) => vec![
            (KnownKey::State.into(), Value::Text("retained".to_owned())),
            (
                KnownKey::RetainedArtifacts.into(),
                retained_artifacts(cleanup),
            ),
        ],
        RunCleanup::Unverified(failure) => vec![
            (KnownKey::State.into(), Value::Text("unverified".to_owned())),
            (KnownKey::Failure.into(), phase_failure(failure)),
        ],
    };
    Value::Object(Object::from_known(entries))
}

/// Every exact mutation failure's structured evidence.
fn mutation_failures(findings: &MutationFailures) -> Value {
    Value::Array(findings.iter().map(mutation_failure).collect())
}

/// One exact mutation candidate and gating state.
fn mutation_failure(finding: &MutationFailure) -> Value {
    let candidate = &finding.candidate;
    Value::Object(Object::from_known(vec![
        (KnownKey::Candidate.into(), mutation_candidate(candidate)),
        (
            KnownKey::Kind.into(),
            Value::Text(finding.kind.name().to_owned()),
        ),
    ]))
}

/// One complete structured cargo-mutants candidate identity.
fn mutation_candidate(candidate: &MutationCandidate) -> Value {
    let (package, file, function, function_span) = candidate.attribution();
    let (return_type, replacement, genre) = candidate.evidence();
    Value::Object(Object::from_known(vec![
        (KnownKey::File.into(), Value::Text(file.to_string())),
        (KnownKey::Function.into(), Value::Text(function.to_string())),
        (
            KnownKey::FunctionSpan.into(),
            source_location(function_span),
        ),
        (KnownKey::Genre.into(), Value::Text(genre.to_owned())),
        (
            KnownKey::MutationSpan.into(),
            source_location(candidate.mutation_span()),
        ),
        (
            KnownKey::Name.into(),
            Value::Text(candidate.name().to_owned()),
        ),
        (KnownKey::Package.into(), Value::Text(package.to_string())),
        (
            KnownKey::Replacement.into(),
            Value::Text(replacement.to_owned()),
        ),
        (
            KnownKey::ReturnType.into(),
            Value::Text(return_type.to_owned()),
        ),
    ]))
}

/// Every exact uncovered item's structured evidence.
fn uncovered_items(findings: &UncoveredItems) -> Value {
    Value::Array(findings.iter().map(uncovered_item).collect())
}

/// One exact uncovered item's structured evidence.
fn uncovered_item(finding: &UncoveredItem) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Dimension.into(),
            coverage_dimension(finding.dimension),
        ),
        (KnownKey::ExecutionCount.into(), Value::Number(0)),
        (KnownKey::Location.into(), source_location(finding.location)),
    ]))
}

/// One coverage dimension's closed structured evidence.
fn coverage_dimension(dimension: CoverageDimension) -> Value {
    let (kind, side_option) = match dimension {
        CoverageDimension::Function => ("function", None),
        CoverageDimension::Line => ("line", None),
        CoverageDimension::Region => ("region", None),
        CoverageDimension::Branch { side } => ("branch", Some(side)),
    };
    let mut entries = vec![(KnownKey::Kind.into(), Value::Text(kind.to_owned()))];
    if let Some(found_side) = side_option {
        entries.push((KnownKey::Side.into(), Value::Text(found_side.to_string())));
    }
    Value::Object(Object::from_known(entries))
}

/// One exact half-open source location's structured evidence.
fn source_location(location: SourceLocation) -> Value {
    Value::Object(Object::from_known(vec![
        (KnownKey::Start.into(), source_position(location.start())),
        (
            KnownKey::EndExclusive.into(),
            source_position(location.end()),
        ),
    ]))
}

/// One exact one-based source position's structured evidence.
fn source_position(position: SourcePosition) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Line.into(),
            Value::Number(NonZeroU64::from(position.line()).get()),
        ),
        (
            KnownKey::Column.into(),
            Value::Number(NonZeroU64::from(position.column()).get()),
        ),
    ]))
}

/// Evidence tests grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::inline_modules,
    reason = "the repository convention colocates unit tests with the code under test"
)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::single_call_fn,
    reason = "each fixture helper names one evidence input so the group bodies read as their contract"
)]
#[expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]
mod tests {
    use crate::cli::Mode;
    use crate::discover::current::{FunctionDisposition, FunctionSelection};
    use crate::discover::targets::Discovery;
    use crate::evidence::{
        Error, Event, LegacyContractPrefixWidening, LegacyContractPrefixWideningProof, Run,
        RunOptions, RunSelection, SchemaVersion,
    };
    use crate::failure::FailureClass;
    use crate::model::contract::{
        BinaryKind, ClassTag, ContractPrefix, ContractSet,
        LegacyContractPrefixWidening as ContractPrefixWidening, Property, RunnerBinaryId,
        TestBinaryId, TestClass, TestId, TestName, Unit,
    };
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier, ModulePath,
        Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName, TargetSet,
        TraitPath, TypePath, Visibility,
    };
    use crate::model::mutation::MutationCandidate;
    use crate::model::repository::{
        AbsolutePath, BuildConfiguration, CargoExecutionInputs, FeatureSelection, ObjectId,
        Profile, RepositoryPath, RepositorySnapshot, Subdirectory, TargetTriple, ToolName,
        ToolProbe, ToolVersions, Version, fixture_cargo_execution_inputs,
    };
    use crate::model::selection::FunctionQuery;
    use crate::model::selector::Selector;
    use crate::model::task::{
        Capture, CoverageClaim, Diagnostic, JobLimit, MutationApplicability, MutationEvidence,
        Observation, RunSummary, SourceLocation, SourcePosition, Task, TaskFailure, TaskOutcome,
        TaskScope, TerminalState, Withheld,
    };
    use core::iter;
    use core::num::NonZeroUsize;
    use std::collections::BTreeSet;
    use std::panic::panic_any;

    mod combined_mutation_refusal {
        mod new {
            use crate::evidence::CombinedMutationRefusal;
            use crate::failure::FailureClass;

            #[test]
            fn retains_the_source_event_and_refusal() {
                let refusal = CombinedMutationRefusal::new(
                    Some("{\"event\":\"invocation_failure\"}\n"),
                    FailureClass::Tooling,
                    "mutation listing refused",
                );

                assert_eq!(refusal.event, Some("{\"event\":\"invocation_failure\"}\n"));
                assert_eq!(refusal.class, FailureClass::Tooling);
                assert_eq!(refusal.detail, "mutation listing refused");
            }
        }
    }

    pub(super) mod combined_document {
        use super::{contracts, options, snapshot, target};
        use crate::cli::Mode;
        use crate::evidence::{
            CombinedMutationRefusal, Error, Run, RunSelection, SchemaVersion, combined_document,
        };
        use crate::failure::FailureClass;
        use crate::model::contract::Unit;
        use crate::model::selector::Selector;
        use crate::model::task::{
            CoverageClaim, Diagnostic, MutationApplicability, Observation, RunSummary, Task,
            TaskOutcome, TaskScope, TerminalState,
        };
        use core::num::NonZeroUsize;

        pub(in crate::evidence) fn phase_with_state(mutation: bool, state: TerminalState) -> Run {
            phase_with_argument(mutation, state, None)
        }

        pub(in crate::evidence) fn phase_with_argument(
            mutation: bool,
            state: TerminalState,
            argument: Option<&str>,
        ) -> Run {
            let (name, mode) = if mutation {
                ("mutated", Mode::Mutation)
            } else {
                ("covered", Mode::Coverage)
            };
            let target = argument.map_or_else(
                || target(name),
                |trait_argument| super::generic_trait_task(trait_argument).target().clone(),
            );
            let scope = if mutation {
                TaskScope::MutationUnit {
                    unit: contracts::<Unit>(target.key()),
                }
            } else {
                TaskScope::CoverageUnit {
                    unit: contracts::<Unit>(target.key()),
                }
            };
            let task = Task::new(target, scope).expect("the phase task must build");
            let summary =
                RunSummary::from_outcomes(snapshot('a'), mode, vec![TaskOutcome { task, state }])
                    .expect("the phase outcome must summarize");
            Run::selected(
                RunSelection::change(Selector::parse("HEAD").expect("the selector must parse")),
                options(),
                summary,
            )
        }

        #[test]
        fn extended_phase_owners_promote_the_combined_summary() {
            let target = super::generic_trait_task("&str").target().clone();
            let selection = RunSelection::AllFunctions {
                selected: vec![target],
                excluded: Vec::new(),
            };
            let phase = |mode| {
                Run::selected(
                    selection.clone(),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), mode, Vec::new())
                        .expect("empty phase must build"),
                )
            };
            let coverage = phase(Mode::Coverage);
            let mutation = phase(Mode::Mutation);
            let document = combined_document(&coverage, Some(&mutation), None, None)
                .expect("phases must compose");
            assert!(
                document
                    .lines()
                    .all(|line| line.contains("\"schema_version\":15"))
            );
            assert!(document.contains("From<&str>"));
        }

        #[test]
        fn orders_both_phase_summaries_before_the_workflow_verdict() {
            let selection =
                RunSelection::change(Selector::parse("HEAD").expect("the selector must parse"));
            let phase = |mode| {
                Run::selected(
                    selection.clone(),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), mode, Vec::new())
                        .expect("the empty phase must compose"),
                )
            };
            let coverage = phase(Mode::Coverage);
            let mutation = phase(Mode::Mutation);

            let document = combined_document(&coverage, Some(&mutation), None, None)
                .expect("both completed phases must compose");
            let mut events = document.lines().map(|line| {
                serde_json::from_str::<serde_json::Value>(line).expect("each event must parse")
            });
            let coverage_event = events
                .next()
                .expect("Coverage summary must precede Mutation");
            let mutation_event = events
                .next()
                .expect("Mutation summary must follow Coverage");
            let workflow_event = events
                .next()
                .expect("the workflow summary must end the run");

            assert!(events.next().is_none());
            assert_eq!(
                coverage_event
                    .pointer("/event")
                    .and_then(serde_json::Value::as_str),
                Some("run_summary")
            );
            assert_eq!(
                coverage_event
                    .pointer("/mode")
                    .and_then(serde_json::Value::as_str),
                Some("coverage")
            );
            assert_eq!(
                mutation_event
                    .pointer("/event")
                    .and_then(serde_json::Value::as_str),
                Some("run_summary")
            );
            assert_eq!(
                mutation_event
                    .pointer("/mode")
                    .and_then(serde_json::Value::as_str),
                Some("mutation")
            );
            assert_eq!(
                workflow_event
                    .pointer("/schema_version")
                    .and_then(serde_json::Value::as_u64),
                Some(14)
            );
            assert_eq!(
                workflow_event
                    .pointer("/event")
                    .and_then(serde_json::Value::as_str),
                Some("workflow_summary")
            );
            assert_eq!(
                workflow_event
                    .pointer("/phases/0/phase")
                    .and_then(serde_json::Value::as_str),
                Some("coverage")
            );
            assert_eq!(
                workflow_event
                    .pointer("/phases/1/phase")
                    .and_then(serde_json::Value::as_str),
                Some("mutation")
            );
        }

        #[test]
        fn records_skipped_mutation_and_refusal_after_coverage() {
            let selection =
                RunSelection::change(Selector::parse("HEAD").expect("the selector must parse"));
            let coverage = Run::selected(
                selection,
                options(),
                RunSummary::from_outcomes(snapshot('a'), Mode::Coverage, Vec::new())
                    .expect("the empty coverage phase must compose"),
            );
            let refusal = CombinedMutationRefusal::new(
                Some("{\"event\":\"invocation_failure\"}\n"),
                FailureClass::Tooling,
                "mutation setup refused",
            );

            let document =
                combined_document(&coverage, None, Some("coverage_failed"), Some(&refusal))
                    .expect("a skipped mutation phase must compose");
            let events = document
                .lines()
                .map(|line| {
                    serde_json::from_str::<serde_json::Value>(line).expect("every event must parse")
                })
                .collect::<Vec<_>>();
            let workflow = events.last().expect("the workflow summary must exist");

            assert_eq!(events.len(), 3);
            assert_eq!(
                events
                    .get(1)
                    .and_then(|event| event.pointer("/event"))
                    .and_then(serde_json::Value::as_str),
                Some("invocation_failure")
            );
            assert_eq!(
                workflow
                    .pointer("/verdict")
                    .and_then(serde_json::Value::as_str),
                Some("failed")
            );
            assert_eq!(
                workflow
                    .pointer("/phases/1/state")
                    .and_then(serde_json::Value::as_str),
                Some("skipped")
            );
            assert_eq!(
                workflow
                    .pointer("/phases/1/reason")
                    .and_then(serde_json::Value::as_str),
                Some("coverage_failed")
            );
        }

        #[test]
        fn distinguishes_passed_and_failed_completed_phases() {
            let coverage_pass = phase_with_state(
                false,
                TerminalState::Passed {
                    observation: Observation::blank()
                        .with_coverage_claim(CoverageClaim::source_level_union(NonZeroUsize::MIN)),
                },
            );
            let mutation_pass = phase_with_state(
                true,
                TerminalState::NotApplicable {
                    reason: MutationApplicability::NoGeneratedMutants,
                },
            );
            let failed = |mutation| {
                phase_with_state(
                    mutation,
                    TerminalState::Refused {
                        class: FailureClass::Verification,
                        detail: Diagnostic::bounded("fixture phase refused"),
                    },
                )
            };
            let coverage_failure = failed(false);
            let mutation_failure = failed(true);

            for (coverage, mutation, expected) in [
                (&coverage_pass, &mutation_pass, "passed"),
                (&coverage_failure, &mutation_pass, "failed"),
                (&coverage_pass, &mutation_failure, "failed"),
            ] {
                let document = combined_document(coverage, Some(mutation), None, None)
                    .expect("completed phase pair must compose");
                let summary: serde_json::Value = serde_json::from_str(
                    document
                        .lines()
                        .last()
                        .expect("a workflow summary must exist"),
                )
                .expect("the workflow summary must parse");
                assert_eq!(
                    summary
                        .pointer("/verdict")
                        .and_then(serde_json::Value::as_str),
                    Some(expected),
                );
            }
        }

        #[test]
        fn preserves_either_phase_render_refusal() {
            let phase = |mode| {
                Run::selected(
                    RunSelection::AllFunctions {
                        selected: Vec::new(),
                        excluded: Vec::new(),
                    },
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), mode, Vec::new())
                        .expect("the empty phase must summarize"),
                )
            };
            let legacy = |mode| phase(mode).with_schema_version_for_test(SchemaVersion::V12);

            assert_eq!(
                combined_document(&legacy(Mode::Coverage), None, Some("coverage_failed"), None),
                Err(Error::LegacyAllFunctions {
                    schema_version: SchemaVersion::V12,
                }),
            );
            assert_eq!(
                combined_document(
                    &phase(Mode::Coverage),
                    Some(&legacy(Mode::Mutation)),
                    None,
                    None
                ),
                Err(Error::LegacyAllFunctions {
                    schema_version: SchemaVersion::V12,
                }),
            );
        }

        #[test]
        fn marks_only_two_empty_phases_as_empty_selection() {
            let empty_phase = |mode| {
                Run::selected(
                    RunSelection::change(Selector::parse("HEAD").expect("the selector must parse")),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), mode, Vec::new())
                        .expect("the empty phase must summarize"),
                )
            };
            let empty_coverage = empty_phase(Mode::Coverage);
            let empty_mutation = empty_phase(Mode::Mutation);
            let coverage = phase_with_state(
                false,
                TerminalState::Passed {
                    observation: Observation::blank()
                        .with_coverage_claim(CoverageClaim::source_level_union(NonZeroUsize::MIN)),
                },
            );
            let mutation = phase_with_state(
                true,
                TerminalState::NotApplicable {
                    reason: MutationApplicability::NoGeneratedMutants,
                },
            );
            for (coverage_phase, mutation_phase, expected) in [
                (&empty_coverage, &empty_mutation, "empty_selection"),
                (&empty_coverage, &mutation, "passed"),
                (&coverage, &empty_mutation, "passed"),
                (&coverage, &mutation, "passed"),
            ] {
                let document = combined_document(coverage_phase, Some(mutation_phase), None, None)
                    .expect("the completed phase verdict must compose");
                let summary: serde_json::Value = serde_json::from_str(
                    document
                        .lines()
                        .last()
                        .expect("the workflow summary must exist"),
                )
                .expect("the workflow summary must parse");
                assert_eq!(
                    summary
                        .pointer("/verdict")
                        .and_then(serde_json::Value::as_str),
                    Some(expected)
                );
            }
        }
    }

    mod workflow_tasks {
        use super::{options, snapshot};
        use crate::cli::Mode;
        use crate::evidence::tests::combined_document::phase_with_state;
        use crate::evidence::{Run, RunSelection, workflow_tasks};
        use crate::failure::FailureClass;
        use crate::model::selector::Selector;
        use crate::model::task::{Diagnostic, RunSummary, TerminalState};

        #[test]
        fn retains_phase_task_identity_and_terminal_state() {
            let empty = Run::selected(
                RunSelection::change(Selector::parse("HEAD").expect("the selector must parse")),
                options(),
                RunSummary::from_outcomes(snapshot('a'), Mode::Coverage, Vec::new())
                    .expect("the empty phase must summarize"),
            );
            assert!(workflow_tasks(&empty).is_empty());

            for (mutation, phase, kind) in [
                (false, "coverage", "coverage-unit"),
                (true, "mutation", "mutation-unit"),
            ] {
                let run = phase_with_state(
                    mutation,
                    TerminalState::Refused {
                        class: FailureClass::Verification,
                        detail: Diagnostic::bounded("fixture task refused"),
                    },
                );
                let tasks = workflow_tasks(&run);
                let task: serde_json::Value = serde_json::from_str(
                    &tasks.first().expect("one phase task must exist").render(),
                )
                .expect("the task entry must parse");

                assert_eq!(tasks.len(), 1);
                assert_eq!(
                    task.pointer("/phase").and_then(serde_json::Value::as_str),
                    Some(phase)
                );
                assert_eq!(
                    task.pointer("/task_kind")
                        .and_then(serde_json::Value::as_str),
                    Some(kind)
                );
                assert_eq!(
                    task.pointer("/state").and_then(serde_json::Value::as_str),
                    Some("refused")
                );
                assert!(
                    task.pointer("/task_id")
                        .and_then(serde_json::Value::as_str)
                        .is_some()
                );
            }
        }
    }

    /// Every legacy schema that erases supported generic trait arguments.
    pub(super) const LEGACY_SCHEMAS: [SchemaVersion; 10] = [
        SchemaVersion::V1,
        SchemaVersion::V2,
        SchemaVersion::V3,
        SchemaVersion::V4,
        SchemaVersion::V5,
        SchemaVersion::V6,
        SchemaVersion::V7,
        SchemaVersion::V8,
        SchemaVersion::V9,
        SchemaVersion::V10,
    ];

    /// One valid invariant-bearing legacy widening proof in either closed
    /// contract class.
    pub(super) fn legacy_prefix_widening_proof(class: TestClass) -> LegacyContractPrefixWidening {
        legacy_prefix_widening_proof_for(class, "Alpha")
    }

    /// One valid invariant-bearing proof retaining an exact generic carrier.
    pub(super) fn legacy_prefix_widening_proof_for(
        class: TestClass,
        argument: &str,
    ) -> LegacyContractPrefixWidening {
        let mut trait_key = key("from");
        trait_key.module_path = ModulePath::default();
        trait_key.owner = Owner::Trait {
            trait_path: TraitPath::parse(&format!("From<{argument}>"))
                .expect("the generic trait path must parse"),
            type_path: TypePath::parse("Error").expect("the implementing type path must parse"),
        };
        let mut inherent_key = key("x");
        inherent_key.module_path = ModulePath::default();
        inherent_key.owner = Owner::Inherent {
            type_path: TypePath::parse("Error::From::From")
                .expect("the inherent type path must parse"),
        };
        let current_ancestor = ContractPrefix::<Unit>::for_function(&trait_key)
            .expect("the generic trait prefix must project");
        let current_descendant = ContractPrefix::<Unit>::for_function(&inherent_key)
            .expect("the inherent prefix must project");
        match class {
            TestClass::Unit => {
                let proof = ContractPrefixWidening::from_projected_order(
                    current_ancestor,
                    current_descendant,
                )
                .expect("the unit projections must form a strict ancestor pair");
                LegacyContractPrefixWidening {
                    proof: LegacyContractPrefixWideningProof::Unit(proof),
                }
            }
            TestClass::Property => {
                let proof = ContractPrefixWidening::from_projected_order(
                    current_ancestor.for_class(),
                    current_descendant.for_class(),
                )
                .expect("the property projections must form a strict ancestor pair");
                LegacyContractPrefixWidening {
                    proof: LegacyContractPrefixWideningProof::Property(proof),
                }
            }
        }
    }

    /// One legacy evidence refusal carrying a valid widening proof.
    pub(super) fn legacy_prefix_widening(schema_version: SchemaVersion, class: TestClass) -> Error {
        Error::LegacyContractPrefixWidening {
            schema_version,
            widening: Box::new(legacy_prefix_widening_proof(class)),
        }
    }

    /// The fixture repository snapshot with the given excluded roots.
    fn snapshot_with_roots(
        head: char,
        excluded_roots: BTreeSet<AbsolutePath>,
    ) -> RepositorySnapshot {
        snapshot_with(
            head,
            excluded_roots,
            ToolVersions::new(vec![(
                ToolName::Rustc,
                Version::parse("1.97.0").expect("the fixture version must parse"),
            )])
            .expect("the fixture pins must build"),
        )
    }

    /// The fixture repository snapshot, with explicit tool identities.
    fn snapshot_with_tools(head: char, tools: ToolVersions) -> RepositorySnapshot {
        snapshot_with(head, BTreeSet::new(), tools)
    }

    /// The fixture repository snapshot, with explicit roots and tools.
    fn snapshot_with(
        head: char,
        excluded_roots: BTreeSet<AbsolutePath>,
        tools: ToolVersions,
    ) -> RepositorySnapshot {
        snapshot_with_cargo_inputs(
            head,
            fixture_cargo_execution_inputs(),
            excluded_roots,
            tools,
        )
    }

    /// The fixture repository snapshot, with explicit Cargo input identity.
    fn snapshot_with_cargo_inputs(
        head: char,
        cargo_execution_inputs: CargoExecutionInputs,
        excluded_roots: BTreeSet<AbsolutePath>,
        tools: ToolVersions,
    ) -> RepositorySnapshot {
        let head_id = ObjectId::parse(&iter::repeat_n(head, 40).collect::<String>())
            .expect("the fixture ID must parse");
        RepositorySnapshot::new(
            AbsolutePath::parse("/home/user/repo").expect("the fixture path must parse"),
            head_id,
            head_id,
            Subdirectory::Root,
            BuildConfiguration {
                target: TargetTriple::parse("aarch64-apple-darwin")
                    .expect("the fixture triple must parse"),
                profile: Profile::Test,
                features: FeatureSelection::Default,
            },
            cargo_execution_inputs,
            excluded_roots,
            tools,
        )
        .expect("the fixture snapshot must record")
    }

    /// The fixture repository snapshot, with the given `HEAD`.
    pub(super) fn snapshot(head: char) -> RepositorySnapshot {
        snapshot_with_roots(head, BTreeSet::new())
    }

    /// A function key in the `model` module with the given name.
    pub(super) fn key(name: &str) -> FunctionKey {
        FunctionKey {
            target: CargoTarget {
                package: PackageName::parse("rust-test-isolator")
                    .expect("the fixture package must parse"),
                name: TargetName::parse("rust-test-isolator").expect("the fixture target parses"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::parse("model").expect("the fixture module must parse"),
            owner: Owner::Free,
            name: Identifier::parse(name).expect("the fixture name must parse"),
        }
    }

    /// A contract set of one covered test for the given key.
    pub(super) fn contracts<Class>(function: &FunctionKey) -> ContractSet<Class>
    where
        Class: ClassTag,
    {
        let prefix = ContractPrefix::<Class>::for_function(function)
            .expect("the fixture function must project to a contract prefix");
        let name = format!("{prefix}::covers_the_contract");
        ContractSet::new(
            function.clone(),
            prefix,
            vec![TestId {
                binary: TestBinaryId {
                    package: PackageName::parse("rust-test-isolator")
                        .expect("the fixture package must parse"),
                    target: TargetName::parse("rust-test-isolator")
                        .expect("the fixture target parses"),
                    kind: BinaryKind::Library,
                    runner_id: RunnerBinaryId::parse("rust-test-isolator")
                        .expect("the fixture binary ID parses"),
                },
                name: TestName::parse(&name).expect("the fixture test name must parse"),
            }],
        )
        .expect("one covered test builds a contract set")
    }

    /// An active public target for the given name.
    pub(super) fn target(name: &str) -> TargetFunction {
        let function = key(name);
        TargetFunction::new(
            FunctionId {
                key: function,
                file: RepositoryPath::parse("src/lib.rs").expect("the fixture path must parse"),
                span: SourceRange::new(0, 32).expect("the fixture span must build"),
            },
            Visibility::PublicContract,
            ExplicitInputs::Present,
            &CfgActivity::Active,
        )
        .expect("an active function is a valid target")
    }

    /// A default-mode task for the given name.
    pub(super) fn task(name: &str) -> Task {
        let function = key(name);
        Task::new(
            target(name),
            TaskScope::TestUnitAndProperty {
                unit: contracts::<Unit>(&function),
                property: contracts::<Property>(&function),
            },
        )
        .expect("a scope naming its own target builds a task")
    }

    /// A default-mode method task for the given name and owner.
    pub(super) fn task_with_owner(name: &str, owner: Owner) -> Task {
        let mut function = key(name);
        function.owner = owner;
        task_with_function(&function)
    }

    /// One generic-trait task for a supported owner argument.
    pub(super) fn generic_trait_task(argument: &str) -> Task {
        task_with_owner(
            "from",
            Owner::Trait {
                trait_path: TraitPath::parse(&format!("From<{argument}>"))
                    .expect("the generic trait path must parse"),
                type_path: TypePath::parse("Error").expect("the implementing type path must parse"),
            },
        )
    }

    /// One legacy-schema run whose distinct current owners collapse to one task identity.
    pub(super) fn legacy_owner_collision(
        schema_version: SchemaVersion,
        first_argument: &str,
        second_argument: &str,
    ) -> Run {
        Run::new(
            Selector::parse("HEAD").expect("the selector must parse"),
            options(),
            RunSummary::from_outcomes(
                snapshot('a'),
                Mode::Test,
                vec![
                    TaskOutcome {
                        task: task("alpha"),
                        state: passed(),
                    },
                    TaskOutcome {
                        task: generic_trait_task(first_argument),
                        state: passed(),
                    },
                    TaskOutcome {
                        task: generic_trait_task(second_argument),
                        state: TerminalState::Refused {
                            class: FailureClass::Verification,
                            detail: Diagnostic::bounded("the second task refused"),
                        },
                    },
                ],
            )
            .expect("the distinct current outcomes must summarize"),
        )
        .with_schema_version_for_test(schema_version)
    }

    /// Verifies the complete typed payload of one legacy projection refusal.
    pub(super) fn assert_legacy_owner_collision(
        error: &Error,
        schema_version: SchemaVersion,
        first_argument: &str,
        second_argument: &str,
    ) {
        assert!(matches!(error, Error::LegacyTaskIdentityCollision { .. }));
        if let Error::LegacyTaskIdentityCollision { collision } = error {
            let mut observed = [
                collision.first().to_string(),
                collision.second().to_string(),
            ];
            observed.sort_unstable();
            let mut expected = [
                format!("model::<From<{first_argument}> for Error>::from#test"),
                format!("model::<From<{second_argument}> for Error>::from#test"),
            ];
            expected.sort_unstable();
            assert_eq!(collision.schema_version(), schema_version);
            assert!(collision.first() < collision.second());
            assert_eq!(observed, expected);
            assert_eq!(
                collision.projected().to_string(),
                "model::<From for Error>::from#test"
            );
        }
    }

    mod legacy_task_identity_collision {
        use crate::evidence::{Error, LegacyTaskIdentityCollision, SchemaVersion};

        fn assert_repeated_task_is_refused() {
            let repeated = super::generic_trait_task("Alpha");
            assert_eq!(
                LegacyTaskIdentityCollision::new(SchemaVersion::V10, &repeated, &repeated,),
                None
            );
        }

        fn collision() -> Result<LegacyTaskIdentityCollision, Error> {
            assert_repeated_task_is_refused();
            let error = super::legacy_owner_collision(SchemaVersion::V10, "Alpha", "Beta")
                .events()
                .expect_err("the lossy legacy projection must refuse");
            match error {
                Error::LegacyTaskIdentityCollision { collision } => Ok(collision),
                other @ (Error::Json { .. }
                | Error::LegacyExtendedOwner { .. }
                | Error::LegacyAllFunctions { .. }
                | Error::LegacyBinaryEntrypoint { .. }
                | Error::UnsupportedSchemaVersion { .. }
                | Error::IntegerOutOfRange { .. }
                | Error::ArtifactPath { .. }
                | Error::LegacyContractPrefixWidening { .. }) => Err(other),
            }
        }

        mod schema_version {
            use super::SchemaVersion;

            #[test]
            fn exposes_the_checked_legacy_schema() {
                assert_eq!(
                    super::collision()
                        .expect("the fixture must produce a collision")
                        .schema_version(),
                    SchemaVersion::V10
                );
            }
        }

        mod first {
            #[test]
            fn exposes_the_first_distinct_current_identity() {
                assert_eq!(
                    super::collision()
                        .expect("the fixture must produce a collision")
                        .first()
                        .to_string(),
                    "model::<From<Alpha> for Error>::from#test"
                );
            }
        }

        mod second {
            #[test]
            fn exposes_the_second_distinct_current_identity() {
                assert_eq!(
                    super::collision()
                        .expect("the fixture must produce a collision")
                        .second()
                        .to_string(),
                    "model::<From<Beta> for Error>::from#test"
                );
            }
        }

        mod projected {
            #[test]
            fn exposes_the_shared_legacy_projection() {
                assert_eq!(
                    super::collision()
                        .expect("the fixture must produce a collision")
                        .projected()
                        .to_string(),
                    "model::<From for Error>::from#test"
                );
            }
        }
    }

    /// The three run-wide projected-prefix relations exercised by Stage 14.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum LegacyPrefixRelation {
        /// Distinct current prefixes whose projections are equal.
        Equal,
        /// Distinct projected prefixes with neither a prefix of the other.
        Sibling,
        /// Disjoint current prefixes whose projections form strict ancestry.
        Widening,
    }

    /// One closed task-scope shape and the contract class it carries.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum LegacyScopeShape {
        /// Default mode with unit contracts only.
        TestUnit,
        /// Default mode with both contract classes.
        TestUnitAndProperty,
        /// Coverage mode with unit contracts only.
        CoverageUnit,
        /// Coverage mode with property contracts only.
        CoverageProperty,
        /// Mutation mode with unit contracts only.
        MutationUnit,
        /// Mutation mode with property contracts only.
        MutationProperty,
    }

    /// Every inhabited task-scope/class pair in the closed scope model.
    pub(super) const LEGACY_SCOPE_CASES: [(LegacyScopeShape, TestClass); 7] = [
        (LegacyScopeShape::TestUnit, TestClass::Unit),
        (LegacyScopeShape::TestUnitAndProperty, TestClass::Unit),
        (LegacyScopeShape::TestUnitAndProperty, TestClass::Property),
        (LegacyScopeShape::CoverageUnit, TestClass::Unit),
        (LegacyScopeShape::CoverageProperty, TestClass::Property),
        (LegacyScopeShape::MutationUnit, TestClass::Unit),
        (LegacyScopeShape::MutationProperty, TestClass::Property),
    ];

    impl LegacyScopeShape {
        /// The verification mode required by this scope shape.
        const fn mode(self) -> Mode {
            match self {
                Self::TestUnit | Self::TestUnitAndProperty => Mode::Test,
                Self::CoverageUnit | Self::CoverageProperty => Mode::Coverage,
                Self::MutationUnit | Self::MutationProperty => Mode::Mutation,
            }
        }
    }

    /// The two public evidence entrypoints that must fail closed together.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum LegacyEvidenceEntrypoint {
        /// Structured event composition.
        Events,
        /// JSONL rendering.
        Render,
    }

    /// One pair of reachable current prefixes with the selected legacy
    /// relation.
    fn legacy_contract_prefix_pair(
        argument: &str,
        relation: LegacyPrefixRelation,
    ) -> (ContractPrefix<Unit>, ContractPrefix<Unit>) {
        let mut trait_key = key("from");
        trait_key.module_path = ModulePath::default();
        trait_key.owner = Owner::Trait {
            trait_path: TraitPath::parse(&format!("From<{argument}>"))
                .expect("the generic trait path must parse"),
            type_path: TypePath::parse("Error").expect("the implementing type path must parse"),
        };
        let mut second_key = key("x");
        second_key.module_path = ModulePath::default();
        second_key.owner = match relation {
            LegacyPrefixRelation::Equal => {
                second_key.name = Identifier::parse("from").expect("the function name must parse");
                Owner::Trait {
                    trait_path: TraitPath::parse("From<Beta>")
                        .expect("the equal generic trait path must parse"),
                    type_path: TypePath::parse("Error")
                        .expect("the implementing type path must parse"),
                }
            }
            LegacyPrefixRelation::Sibling => Owner::Inherent {
                type_path: TypePath::parse("Error::From::Other")
                    .expect("the sibling type path must parse"),
            },
            LegacyPrefixRelation::Widening => Owner::Inherent {
                type_path: TypePath::parse("Error::From::From")
                    .expect("the descendant type path must parse"),
            },
        };
        (
            ContractPrefix::for_function(&trait_key)
                .expect("the generic trait prefix must project"),
            ContractPrefix::for_function(&second_key)
                .expect("the related current prefix must project"),
        )
    }

    /// One single-prefix contract set for a private cross-task witness.
    fn legacy_contract_set<Class>(
        target: &FunctionKey,
        prefix: ContractPrefix<Class>,
        leaf: &str,
    ) -> ContractSet<Class>
    where
        Class: ClassTag,
    {
        let test = TestId {
            binary: TestBinaryId {
                package: PackageName::parse("rust-test-isolator")
                    .expect("the fixture package must parse"),
                target: TargetName::parse("rust-test-isolator")
                    .expect("the fixture target must parse"),
                kind: BinaryKind::Library,
                runner_id: RunnerBinaryId::parse("rust-test-isolator")
                    .expect("the fixture binary ID must parse"),
            },
            name: TestName::parse(&format!("{prefix}::{leaf}"))
                .expect("the fixture test name must parse"),
        };
        ContractSet::new(target.clone(), prefix, vec![test])
            .expect("one exact private-task contract must build")
    }

    /// One private task carrying the prefixes admitted by its closed scope.
    fn legacy_contract_task(
        shape: LegacyScopeShape,
        name: &str,
        unit_prefix: ContractPrefix<Unit>,
        property_prefix: ContractPrefix<Property>,
    ) -> Task {
        let mut function = key(name);
        function.module_path = ModulePath::default();
        let unit = legacy_contract_set(&function, unit_prefix, "unit_case");
        let property = legacy_contract_set(&function, property_prefix, "property_case");
        let target = TargetFunction::new(
            FunctionId {
                key: function,
                file: RepositoryPath::parse("src/lib.rs").expect("the fixture path must parse"),
                span: SourceRange::new(0, 32).expect("the fixture span must build"),
            },
            Visibility::PrivateImplementation,
            ExplicitInputs::Present,
            &CfgActivity::Active,
        )
        .expect("the active private helper must build");
        let scope = match shape {
            LegacyScopeShape::TestUnit => TaskScope::TestUnit { unit },
            LegacyScopeShape::TestUnitAndProperty => {
                TaskScope::TestUnitAndProperty { unit, property }
            }
            LegacyScopeShape::CoverageUnit => TaskScope::CoverageUnit { unit },
            LegacyScopeShape::CoverageProperty => TaskScope::CoverageProperty { property },
            LegacyScopeShape::MutationUnit => TaskScope::MutationUnit { unit },
            LegacyScopeShape::MutationProperty => TaskScope::MutationProperty { property },
        };
        Task::new(target, scope).expect("the selected class contracts name the private helper")
    }

    /// One two-task run whose selected class has the requested projected
    /// relation while the other class remains a structural sibling control.
    pub(super) fn legacy_prefix_relation_run_for_scope(
        schema_version: SchemaVersion,
        shape: LegacyScopeShape,
        class: TestClass,
        relation: LegacyPrefixRelation,
        reverse_current_order: bool,
    ) -> Run {
        let argument = if reverse_current_order {
            "Zeta"
        } else {
            "Alpha"
        };
        let selected = legacy_contract_prefix_pair(argument, relation);
        let safe = legacy_contract_prefix_pair(argument, LegacyPrefixRelation::Sibling);
        if relation == LegacyPrefixRelation::Widening {
            assert_eq!(
                selected.0.to_string() < selected.1.to_string(),
                !reverse_current_order
            );
            assert!(
                ContractPrefixWidening::from_projected_order(
                    selected.0.clone(),
                    selected.1.clone(),
                )
                .is_some()
            );
        }
        let (first_unit, second_unit, first_property, second_property): (
            ContractPrefix<Unit>,
            ContractPrefix<Unit>,
            ContractPrefix<Property>,
            ContractPrefix<Property>,
        ) = match class {
            TestClass::Unit => (
                selected.0,
                selected.1,
                safe.0.for_class(),
                safe.1.for_class(),
            ),
            TestClass::Property => (
                safe.0,
                safe.1,
                selected.0.for_class(),
                selected.1.for_class(),
            ),
        };
        let outcomes = vec![
            TaskOutcome {
                task: legacy_contract_task(shape, "ancestor_helper", first_unit, first_property),
                state: TerminalState::Refused {
                    class: FailureClass::Verification,
                    detail: Diagnostic::bounded("the fixture task refused after execution"),
                },
            },
            TaskOutcome {
                task: legacy_contract_task(
                    shape,
                    "descendant_helper",
                    second_unit,
                    second_property,
                ),
                state: TerminalState::Refused {
                    class: FailureClass::Verification,
                    detail: Diagnostic::bounded("the fixture task refused after execution"),
                },
            },
        ];
        Run::new(
            Selector::parse("HEAD").expect("the selector must parse"),
            options(),
            RunSummary::from_outcomes(snapshot('a'), shape.mode(), outcomes)
                .expect("the distinct current outcomes must summarize"),
        )
        .with_schema_version_for_test(schema_version)
    }

    /// The original both-class widening fixture used by equality, sibling,
    /// and V11 controls.
    pub(super) fn legacy_prefix_relation_run(
        schema_version: SchemaVersion,
        class: TestClass,
        relation: LegacyPrefixRelation,
        reverse_current_order: bool,
    ) -> Run {
        legacy_prefix_relation_run_for_scope(
            schema_version,
            LegacyScopeShape::TestUnitAndProperty,
            class,
            relation,
            reverse_current_order,
        )
    }

    /// One three-key run where frozen wire order interposes a structural
    /// sibling between a strict projected ancestor and descendant.
    pub(super) fn legacy_interposed_prefix_widening_run(
        schema_version: SchemaVersion,
        class: TestClass,
        reverse_current_order: bool,
    ) -> Run {
        let argument = if reverse_current_order {
            "Zeta"
        } else {
            "Alpha"
        };
        let (ancestor, descendant) =
            legacy_contract_prefix_pair(argument, LegacyPrefixRelation::Widening);
        assert_eq!(
            ancestor.to_string() < descendant.to_string(),
            !reverse_current_order
        );
        let mut interference_key = key("z");
        interference_key.module_path = ModulePath::default();
        interference_key.owner = Owner::Inherent {
            type_path: TypePath::parse("Error::From")
                .expect("the interference type path must parse"),
        };
        let interference = ContractPrefix::for_function(&interference_key)
            .expect("the interference prefix must project");
        let safe_prefix = |owner: &str| {
            let mut safe_key = key("x");
            safe_key.module_path = ModulePath::default();
            safe_key.owner = Owner::Inherent {
                type_path: TypePath::parse(owner).expect("the safe type path must parse"),
            };
            ContractPrefix::<Unit>::for_function(&safe_key)
                .expect("the safe sibling prefix must project")
        };
        let selected = [ancestor, interference, descendant];
        let safe = [
            safe_prefix("Error::SafeAncestor"),
            safe_prefix("Error::SafeInterference"),
            safe_prefix("Error::SafeDescendant"),
        ];
        let (unit, property): ([ContractPrefix<Unit>; 3], [ContractPrefix<Property>; 3]) =
            match class {
                TestClass::Unit => (selected, safe.map(|prefix| prefix.for_class())),
                TestClass::Property => (safe, selected.map(|prefix| prefix.for_class())),
            };
        let [ancestor_unit, interference_unit, descendant_unit] = unit;
        let [
            ancestor_property,
            interference_property,
            descendant_property,
        ] = property;
        let state = || TerminalState::Refused {
            class: FailureClass::Verification,
            detail: Diagnostic::bounded("the fixture task refused after execution"),
        };
        let outcomes = vec![
            TaskOutcome {
                task: legacy_contract_task(
                    LegacyScopeShape::TestUnitAndProperty,
                    "a_ancestor_helper",
                    ancestor_unit,
                    ancestor_property,
                ),
                state: state(),
            },
            TaskOutcome {
                task: legacy_contract_task(
                    LegacyScopeShape::TestUnitAndProperty,
                    "b_interference_helper",
                    interference_unit,
                    interference_property,
                ),
                state: state(),
            },
            TaskOutcome {
                task: legacy_contract_task(
                    LegacyScopeShape::TestUnitAndProperty,
                    "c_descendant_helper",
                    descendant_unit,
                    descendant_property,
                ),
                state: state(),
            },
        ];
        Run::new(
            Selector::parse("HEAD").expect("the selector must parse"),
            options(),
            RunSummary::from_outcomes(snapshot('a'), Mode::Test, outcomes)
                .expect("the three distinct current outcomes must summarize"),
        )
        .with_schema_version_for_test(schema_version)
    }

    /// The selected class's contract prefix from one task-observation JSON
    /// object; summaries intentionally carry no contract scope.
    fn append_legacy_contract_scope(
        document: &serde_json::Value,
        class: TestClass,
        scopes: &mut Vec<String>,
    ) {
        let event = document
            .pointer("/event")
            .expect("every evidence document must name its event")
            .as_str()
            .expect("the event name must be text");
        if event == "run_summary" {
            return;
        }
        assert_eq!(event, "task_observation");
        let contracts = document
            .pointer("/contracts")
            .and_then(serde_json::Value::as_array)
            .expect("the task observation must carry contract evidence");
        let selected = contracts
            .iter()
            .find(|contract| {
                contract.get("class").and_then(serde_json::Value::as_str) == Some(class.name())
            })
            .expect("the selected class contract must exist");
        scopes.push(
            selected
                .get("prefix")
                .and_then(serde_json::Value::as_str)
                .expect("the selected class prefix must be text")
                .to_owned(),
        );
    }

    /// The selected class's ordered scopes from structured events.
    fn legacy_contract_scopes_from_events(events: &[Event], class: TestClass) -> Vec<String> {
        let mut scopes = Vec::new();
        for event in events {
            let document = serde_json::from_str::<serde_json::Value>(&event.render())
                .expect("the structured event must parse");
            append_legacy_contract_scope(&document, class, &mut scopes);
        }
        scopes
    }

    /// The selected class's ordered scopes from one rendered JSONL document.
    fn legacy_contract_scopes_from_rendered(rendered: &str, class: TestClass) -> Vec<String> {
        let mut scopes = Vec::new();
        for line in rendered.lines() {
            let document = serde_json::from_str::<serde_json::Value>(line)
                .expect("the rendered event must parse");
            append_legacy_contract_scope(&document, class, &mut scopes);
        }
        scopes
    }

    /// One evidence entrypoint's document count and selected-class scopes.
    fn legacy_entrypoint_observation(
        run: &Run,
        entrypoint: LegacyEvidenceEntrypoint,
        class: TestClass,
    ) -> Result<(usize, Vec<String>), Error> {
        match entrypoint {
            LegacyEvidenceEntrypoint::Events => run.events().map(|events| {
                let scopes = legacy_contract_scopes_from_events(&events, class);
                (events.len(), scopes)
            }),
            LegacyEvidenceEntrypoint::Render => run.render().map(|rendered| {
                let scopes = legacy_contract_scopes_from_rendered(&rendered, class);
                (rendered.lines().count(), scopes)
            }),
        }
    }

    /// The one known Red mismatch: a legacy entrypoint still composes both
    /// unsafe cross-task scopes instead of returning the typed refusal.
    #[derive(Debug, PartialEq, Eq)]
    struct UnrefusedLegacyPrefixWidening {
        schema_version: SchemaVersion,
        class: TestClass,
        entrypoint: LegacyEvidenceEntrypoint,
        document_count: usize,
        scopes: Vec<String>,
    }

    /// The final assertion shared unchanged by the Red and Green states.
    #[expect(
        clippy::panic,
        reason = "the retained Red catches and types only this exact known mismatch"
    )]
    pub(super) fn final_legacy_prefix_widening_assertion(
        run: &Run,
        schema_version: SchemaVersion,
        class: TestClass,
        entrypoint: LegacyEvidenceEntrypoint,
        reverse_current_order: bool,
    ) {
        let argument = if reverse_current_order {
            "Zeta"
        } else {
            "Alpha"
        };
        let expected = Error::LegacyContractPrefixWidening {
            schema_version,
            widening: Box::new(legacy_prefix_widening_proof_for(class, argument)),
        };
        match legacy_entrypoint_observation(run, entrypoint, class) {
            Err(observed) => assert_eq!(observed, expected),
            Ok((document_count, scopes)) => panic_any(UnrefusedLegacyPrefixWidening {
                schema_version,
                class,
                entrypoint,
                document_count,
                scopes,
            }),
        }
    }

    /// The final three-key assertion shared unchanged by its Red and Green
    /// states.
    #[expect(
        clippy::panic,
        reason = "the retained Red catches and types only this exact known mismatch"
    )]
    pub(super) fn final_interposed_legacy_prefix_widening_assertion(
        run: &Run,
        schema_version: SchemaVersion,
        class: TestClass,
        entrypoint: LegacyEvidenceEntrypoint,
        reverse_current_order: bool,
    ) {
        let argument = if reverse_current_order {
            "Zeta"
        } else {
            "Alpha"
        };
        let expected = Error::LegacyContractPrefixWidening {
            schema_version,
            widening: Box::new(legacy_prefix_widening_proof_for(class, argument)),
        };
        match legacy_entrypoint_observation(run, entrypoint, class) {
            Err(observed) => assert_eq!(observed, expected),
            Ok((document_count, scopes)) => panic_any(UnrefusedLegacyPrefixWidening {
                schema_version,
                class,
                entrypoint,
                document_count,
                scopes,
            }),
        }
    }

    /// Verifies that the three-key counterexample remains disjoint and exact
    /// in the current schema.
    pub(super) fn assert_interposed_v11_exactness(
        entrypoint: LegacyEvidenceEntrypoint,
        class: TestClass,
        reverse_current_order: bool,
    ) {
        let run =
            legacy_interposed_prefix_widening_run(SchemaVersion::V11, class, reverse_current_order);
        let (document_count, scopes) = legacy_entrypoint_observation(&run, entrypoint, class)
            .expect("V11 must retain the three disjoint exact current prefixes");
        let module = class.module_name();
        let argument = if reverse_current_order {
            "zeta"
        } else {
            "alpha"
        };
        assert_eq!(document_count, 4);
        assert_eq!(
            scopes,
            vec![
                format!("{module}::error::from::{argument}"),
                format!("{module}::error::from::z"),
                format!("{module}::error::from::from::x"),
            ]
        );
    }

    /// Verifies equality, sibling, and V11 controls for one evidence
    /// entrypoint, class, and current-prefix ordering.
    pub(super) fn assert_legacy_prefix_controls(
        entrypoint: LegacyEvidenceEntrypoint,
        class: TestClass,
        reverse_current_order: bool,
    ) {
        let module = class.module_name();
        for schema_version in LEGACY_SCHEMAS {
            let equal = legacy_prefix_relation_run(
                schema_version,
                class,
                LegacyPrefixRelation::Equal,
                reverse_current_order,
            );
            let (_, equal_scopes) = legacy_entrypoint_observation(&equal, entrypoint, class)
                .expect("equal legacy projections must canonicalize without refusal");
            assert_eq!(
                equal_scopes,
                vec![
                    format!("{module}::error::from::from"),
                    format!("{module}::error::from::from"),
                ]
            );
            let sibling = legacy_prefix_relation_run(
                schema_version,
                class,
                LegacyPrefixRelation::Sibling,
                reverse_current_order,
            );
            let (_, sibling_scopes) = legacy_entrypoint_observation(&sibling, entrypoint, class)
                .expect("structural sibling projections must compose");
            assert_eq!(
                sibling_scopes,
                vec![
                    format!("{module}::error::from::from"),
                    format!("{module}::error::from::other::x"),
                ]
            );
        }
        let current = legacy_prefix_relation_run(
            SchemaVersion::V11,
            class,
            LegacyPrefixRelation::Widening,
            reverse_current_order,
        );
        let (_, current_scopes) = legacy_entrypoint_observation(&current, entrypoint, class)
            .expect("V11 must retain the disjoint exact current prefixes");
        let argument = if reverse_current_order {
            "zeta"
        } else {
            "alpha"
        };
        assert_eq!(
            current_scopes,
            vec![
                format!("{module}::error::from::{argument}"),
                format!("{module}::error::from::from::x"),
            ]
        );
    }

    /// A default-mode task for one exact fixture function key.
    fn task_with_function(function: &FunctionKey) -> Task {
        let target = TargetFunction::new(
            FunctionId {
                key: function.clone(),
                file: RepositoryPath::parse("src/lib.rs").expect("the fixture path must parse"),
                span: SourceRange::new(0, 32).expect("the fixture span must build"),
            },
            Visibility::PublicContract,
            ExplicitInputs::Present,
            &CfgActivity::Active,
        )
        .expect("an active method is a valid target");
        Task::new(
            target,
            TaskScope::TestUnitAndProperty {
                unit: contracts::<Unit>(function),
                property: contracts::<Property>(function),
            },
        )
        .expect("a scope naming its own function builds a task")
    }

    /// The inherent-method owner used by structured-identity fixtures.
    pub(super) fn inherent_owner() -> Owner {
        Owner::Inherent {
            type_path: TypePath::parse("Worker").expect("the fixture type path must parse"),
        }
    }

    /// The trait-method owner used by structured-identity fixtures.
    pub(super) fn trait_owner() -> Owner {
        Owner::Trait {
            trait_path: TraitPath::parse("Execute").expect("the fixture trait path must parse"),
            type_path: TypePath::parse("Worker").expect("the fixture type path must parse"),
        }
    }

    /// A passing terminal state.
    fn passed() -> TerminalState {
        TerminalState::Passed {
            observation: Observation::captured(
                Capture::new("", 0).expect("an empty capture records"),
                Capture::new("", 0).expect("an empty capture records"),
            ),
        }
    }

    /// The fixture run options.
    pub(super) fn options() -> RunOptions {
        RunOptions {
            jobs: JobLimit::new(NonZeroUsize::new(4).expect("four is positive"))
                .expect("the fixture limit builds"),
            fail_fast: false,
        }
    }

    /// A run with the given selector text, `HEAD`, and task names.
    fn run(selector: &str, head: char, tasks: &[&str]) -> Run {
        let outcomes: Vec<TaskOutcome> = tasks
            .iter()
            .map(|name| TaskOutcome {
                task: task(name),
                state: passed(),
            })
            .collect();
        Run::new(
            Selector::parse(selector).expect("the fixture selector must parse"),
            options(),
            RunSummary::from_outcomes(snapshot(head), Mode::Test, outcomes)
                .expect("the fixture outcomes record"),
        )
    }

    /// One completed function selection with exact test-owned query entries.
    fn function_selection(entries: &[(&str, &str, FunctionDisposition)]) -> FunctionSelection {
        let targets = entries
            .iter()
            .map(|(_query, name, _disposition)| target(name))
            .collect::<Vec<_>>();
        let discovery = Discovery::from_current(
            TargetSet::new(targets.clone()).expect("the fixture targets must build"),
            Vec::new(),
        );
        FunctionSelection::for_test(
            discovery,
            entries
                .iter()
                .zip(targets)
                .map(|((query, _name, disposition), target)| {
                    (
                        FunctionQuery::parse_query(query).expect("the fixture query must parse"),
                        target,
                        *disposition,
                    )
                })
                .collect(),
        )
    }

    /// Verifies two-target legacy ordering through rendered evidence.
    pub(super) fn assert_legacy_generic_order() {
        selection_evidence::assert_v10_projects_before_canonicalizing_generic_targets();
    }

    /// Verifies every task-scope shape through its rendered contract evidence.
    pub(super) fn assert_every_task_scope_renders() {
        let function = key("scope");
        let unit = contracts::<Unit>(&function);
        let property = contracts::<Property>(&function);
        let scopes = [
            TaskScope::TestUnit { unit: unit.clone() },
            TaskScope::TestUnitAndProperty {
                unit: unit.clone(),
                property: property.clone(),
            },
            TaskScope::CoverageUnit { unit: unit.clone() },
            TaskScope::CoverageProperty {
                property: property.clone(),
            },
            TaskScope::MutationUnit { unit },
            TaskScope::MutationProperty { property },
        ];

        let rendered = scopes.map(|scope| super::contracts(SchemaVersion::V11, &scope).render());

        assert!(
            rendered
                .iter()
                .all(|evidence| evidence.contains("\"class\""))
        );
        assert!(
            rendered
                .get(1)
                .is_some_and(|evidence| evidence.contains("\"property\""))
        );
    }

    /// Verifies task and summary composition refusal propagation.
    pub(super) fn assert_composed_event_refusals_propagate() {
        let function = key("covered");
        let run = Run::new(
            Selector::parse("HEAD").expect("the coverage selector must parse"),
            options(),
            RunSummary::from_outcomes(
                snapshot('a'),
                Mode::Coverage,
                vec![TaskOutcome {
                    task: Task::new(
                        target("covered"),
                        TaskScope::CoverageUnit {
                            unit: contracts::<Unit>(&function),
                        },
                    )
                    .expect("the coverage task must build"),
                    state: TerminalState::Passed {
                        observation: Observation::blank().with_coverage_claim(
                            CoverageClaim::source_level_union(NonZeroUsize::MIN),
                        ),
                    },
                }],
            )
            .expect("the coverage outcome must summarize"),
        );
        let refusal = || super::Error::IntegerOutOfRange {
            domain: "generated function count",
            value: 1,
        };
        let task_error = run
            .composed_events(&mut |_claim| Err(refusal()))
            .expect_err("the task claim refusal must propagate");
        let mut calls: u8 = 0;
        let summary_error = run
            .composed_events(&mut |claim| {
                calls = calls.wrapping_add(1);
                if calls == 1 {
                    super::coverage_claim(claim)
                } else {
                    Err(refusal())
                }
            })
            .expect_err("the summary claim refusal must propagate");

        assert!(matches!(task_error, super::Error::IntegerOutOfRange { .. }));
        assert!(matches!(
            summary_error,
            super::Error::IntegerOutOfRange { .. }
        ));
    }

    /// Verifies every owner shape through the public rendered-run boundary.
    pub(super) fn assert_every_owner_shape_renders(argument: &str) {
        let mut root_function = key("root_render");
        root_function.module_path = ModulePath::default();
        let cases = [
            (
                "model::render".to_owned(),
                task("render"),
                passed(),
                "\"kind\":\"free\"".to_owned(),
            ),
            (
                "root_render".to_owned(),
                task_with_function(&root_function),
                passed(),
                "\"kind\":\"free\"".to_owned(),
            ),
            (
                "model::Worker::render".to_owned(),
                task_with_owner(
                    "render",
                    Owner::Inherent {
                        type_path: TypePath::parse("Worker")
                            .expect("the inherent owner must parse"),
                    },
                ),
                TerminalState::Failed {
                    observation: Observation::blank(),
                    failure: TaskFailure::ZeroTestsSelected,
                },
                "\"kind\":\"inherent\"".to_owned(),
            ),
            (
                format!("model::<From<{argument}> for Error>::from"),
                task_with_owner(
                    "from",
                    Owner::Trait {
                        trait_path: TraitPath::parse(&format!("From<{argument}>"))
                            .expect("the generic trait owner must parse"),
                        type_path: TypePath::parse("Error")
                            .expect("the implementing type must parse"),
                    },
                ),
                TerminalState::Refused {
                    class: FailureClass::Tooling,
                    detail: Diagnostic::new("the runner refused")
                        .expect("the refusal detail must build"),
                },
                format!("From<{argument}>"),
            ),
        ];
        for (query, task, state, current_marker) in cases {
            let target = task.target().clone();
            let selected = FunctionSelection::for_test(
                Discovery::from_current(
                    TargetSet::new(vec![target.clone()]).expect("one target must build"),
                    Vec::new(),
                ),
                vec![(
                    FunctionQuery::parse_query(&query).expect("the exact query must parse"),
                    target,
                    FunctionDisposition::Selected,
                )],
            );
            for version in [SchemaVersion::V10, SchemaVersion::V11] {
                let run = Run::selected(
                    RunSelection::functions(&selected),
                    options(),
                    RunSummary::from_outcomes(
                        snapshot('a'),
                        Mode::Test,
                        vec![TaskOutcome {
                            task: task.clone(),
                            state: state.clone(),
                        }],
                    )
                    .expect("the owner outcome must summarize"),
                )
                .with_schema_version_for_test(version);

                let rendered = run.render().expect("the owner run must render");

                assert!(rendered.contains("\"task_count\":1"));
                if version == SchemaVersion::V11 {
                    assert!(rendered.contains(&current_marker));
                }
            }
        }

        assert_legacy_target_detail_renders();
        assert_legacy_failure_shapes_render();
        assert_coverage_and_withheld_summary_shapes_render();
        assert_mutation_summary_shapes_render();
        assert_base_selector_renders();
    }

    /// Verifies the pre-structured target projection through rendered evidence.
    fn assert_legacy_target_detail_renders() {
        for version in [
            SchemaVersion::V1,
            SchemaVersion::V2,
            SchemaVersion::V4,
            SchemaVersion::V6,
        ] {
            let rendered = Run::new(
                Selector::parse("HEAD").expect("the legacy selector must parse"),
                options(),
                RunSummary::from_outcomes(
                    snapshot('a'),
                    Mode::Test,
                    vec![TaskOutcome {
                        task: task("legacy"),
                        state: passed(),
                    }],
                )
                .expect("the legacy outcome must summarize"),
            )
            .with_schema_version_for_test(version)
            .render()
            .expect("the legacy run must render");
            assert!(!rendered.contains("\"owner\""));
        }
    }

    /// Verifies compact and extended pre-structured task failures.
    fn assert_legacy_failure_shapes_render() {
        let states = [
            TerminalState::Failed {
                observation: Observation::blank(),
                failure: TaskFailure::ZeroTestsSelected,
            },
            TerminalState::Refused {
                class: FailureClass::Tooling,
                detail: Diagnostic::new("the legacy runner refused")
                    .expect("the refusal detail must build"),
            },
        ];
        for state in states {
            for version in [SchemaVersion::V5, SchemaVersion::V6] {
                let document = Run::new(
                    Selector::parse("HEAD").expect("the legacy selector must parse"),
                    options(),
                    RunSummary::from_outcomes(
                        snapshot('a'),
                        Mode::Test,
                        vec![TaskOutcome {
                            task: task("legacy_failure"),
                            state: state.clone(),
                        }],
                    )
                    .expect("the legacy failure must summarize"),
                )
                .with_schema_version_for_test(version)
                .render()
                .expect("the legacy failure must render");
                let event: serde_json::Value = serde_json::from_str(
                    document.lines().next().expect("the task event must exist"),
                )
                .expect("the task event must parse");
                let failure = event
                    .pointer("/failure")
                    .expect("the nested failure must exist");

                assert_eq!(
                    failure.get("checked").is_some(),
                    version == SchemaVersion::V6
                );
                assert!(failure.get("target_detail").is_none());
            }
        }
    }

    /// One mutation task for the summary-shape fixtures.
    fn mutation_task(function: &FunctionKey) -> Task {
        Task::new(
            target("mutated"),
            TaskScope::MutationUnit {
                unit: contracts::<Unit>(function),
            },
        )
        .expect("the mutation task must build")
    }

    /// Verifies coverage and withheld terminal summary shapes.
    fn assert_coverage_and_withheld_summary_shapes_render() {
        let function = key("mutated");
        let covered = Run::new(
            Selector::parse("HEAD").expect("the coverage selector must parse"),
            options(),
            RunSummary::from_outcomes(
                snapshot('a'),
                Mode::Coverage,
                vec![TaskOutcome {
                    task: Task::new(
                        target("mutated"),
                        TaskScope::CoverageUnit {
                            unit: contracts::<Unit>(&function),
                        },
                    )
                    .expect("the coverage task must build"),
                    state: TerminalState::Passed {
                        observation: Observation::blank().with_coverage_claim(
                            CoverageClaim::source_level_union(NonZeroUsize::MIN),
                        ),
                    },
                }],
            )
            .expect("the coverage claim must summarize"),
        )
        .render()
        .expect("the coverage claim must render");

        assert!(covered.contains("\"coverage_claim\""));
        let withheld = Run::new(
            Selector::parse("HEAD").expect("the withheld selector must parse"),
            options(),
            RunSummary::from_outcomes(
                snapshot('a'),
                Mode::Mutation,
                vec![TaskOutcome {
                    task: mutation_task(&function),
                    state: TerminalState::Withheld {
                        reason: Withheld::Cancelled,
                    },
                }],
            )
            .expect("the withheld task must summarize"),
        )
        .render()
        .expect("the withheld task must render");

        assert!(withheld.contains("\"state\":\"cancelled\""));
    }

    /// Verifies mutation applicability and accounted-evidence summary shapes.
    fn assert_mutation_summary_shapes_render() {
        let function = key("mutated");
        let location = SourceLocation::new(
            SourcePosition::new(1, 1).expect("the mutation start must build"),
            SourcePosition::new(1, 2).expect("the mutation end must build"),
        )
        .expect("the mutation location must build");
        let candidate = MutationCandidate::new(
            RepositoryPath::parse("src/lib.rs").expect("the mutation path must parse"),
            Identifier::parse("mutated").expect("the mutation function must parse"),
            location,
            "FnValue".to_owned(),
            location,
            "replace mutated with 0".to_owned(),
            PackageName::parse("model").expect("the mutation package must parse"),
            "0".to_owned(),
            "-> u64".to_owned(),
        );
        for version in [SchemaVersion::V9, SchemaVersion::V10] {
            let rendered = Run::new(
                Selector::parse("HEAD").expect("the mutation selector must parse"),
                options(),
                RunSummary::from_outcomes(
                    snapshot('a'),
                    Mode::Mutation,
                    vec![TaskOutcome {
                        task: mutation_task(&function),
                        state: TerminalState::NotApplicable {
                            reason: MutationApplicability::NoGeneratedMutants,
                        },
                    }],
                )
                .expect("the mutation applicability must summarize"),
            )
            .with_schema_version_for_test(version)
            .render()
            .expect("the mutation applicability must render");

            assert_eq!(
                rendered.contains("\"mutation_applicability\""),
                version == SchemaVersion::V10
            );
        }
        let accounted = Run::new(
            Selector::parse("HEAD").expect("the mutation selector must parse"),
            options(),
            RunSummary::from_outcomes(
                snapshot('a'),
                Mode::Mutation,
                vec![TaskOutcome {
                    task: mutation_task(&function),
                    state: TerminalState::Passed {
                        observation: Observation::blank().with_mutation_evidence(
                            MutationEvidence::new(vec![candidate], Vec::new()),
                        ),
                    },
                }],
            )
            .expect("the accounted mutation must summarize"),
        )
        .render()
        .expect("the accounted mutation must render");

        assert!(accounted.contains("\"mutation_evidence\""));
    }

    /// Verifies a normalized base-to-head selector through rendered evidence.
    fn assert_base_selector_renders() {
        let selected =
            function_selection(&[("model::render", "render", FunctionDisposition::Selected)]);
        let rendered = Run::selected(
            RunSelection::changed_functions(
                Selector::parse("main..").expect("the base selector must parse"),
                &selected,
            ),
            options(),
            RunSummary::from_outcomes(snapshot('a'), Mode::Test, Vec::new())
                .expect("the empty summary must build"),
        )
        .render()
        .expect("the base-selected run must render");

        assert!(rendered.contains("\"start\":\"main\""));
    }

    /// The `Error` rendering and source contracts.
    mod error_contract {
        use super::super::{coverage_claim_with, evidence_integer};
        use crate::evidence::json;
        use crate::evidence::{Error, SchemaVersion};
        use crate::model::repository::Error as RepositoryError;
        use crate::model::task::CoverageClaim;
        use core::error::Error as _;
        use core::num::NonZeroUsize;

        #[test]
        fn a_json_error_retains_and_renders_its_source() {
            let error = Error::from(json::Error::EmptyKey);
            assert_eq!(
                error.to_string(),
                "evidence could not be composed: an object key must not be empty"
            );
            assert!(error.source().is_some());
        }

        #[test]
        fn an_artifact_path_error_retains_and_renders_its_source() {
            let error = Error::ArtifactPath {
                source: RepositoryError::TooLong {
                    domain: "path",
                    limit: 4,
                    length: 5,
                },
            };

            assert_eq!(
                error.to_string(),
                "artifact presentation path could not be composed: path is 5 bytes, above the 4-byte limit"
            );
            assert!(error.source().is_some());
        }

        #[test]
        fn an_unsupported_version_has_no_source() {
            let error = SchemaVersion::parse("16").expect_err("version sixteen is unsupported");
            assert_eq!(
                error.to_string(),
                "evidence schema version \"16\" is not supported by this build"
            );
            assert!(error.source().is_none());
        }

        #[test]
        fn an_out_of_range_integer_has_no_source() {
            let error = evidence_integer(u128::MAX, usize::MAX)
                .expect_err("a wider integer must fail closed");

            assert_eq!(
                error.to_string(),
                format!(
                    "generated function count {} cannot fit the evidence integer carrier",
                    usize::MAX
                )
            );
            assert!(error.source().is_none());
        }

        #[test]
        fn claim_composition_propagates_an_integer_refusal() {
            let claim = CoverageClaim::source_level_union(NonZeroUsize::MIN);
            let refuse = |_count| {
                Err(Error::IntegerOutOfRange {
                    domain: "generated function count",
                    value: 1,
                })
            };

            let error = coverage_claim_with(claim, refuse)
                .expect_err("the injected integer refusal must propagate");

            assert!(matches!(error, Error::IntegerOutOfRange { value: 1, .. }));
        }
    }

    /// The invariant-bearing legacy widening evidence carrier.
    mod legacy_contract_prefix_widening {
        /// The `fmt::Display for LegacyContractPrefixWidening` owner.
        mod fmt {
            /// The `Display` trait component.
            mod display {
                /// The `fmt` function contract.
                mod fmt {
                    use crate::model::contract::TestClass;

                    #[test]
                    fn renders_both_closed_proof_classes() {
                        let observed = [TestClass::Unit, TestClass::Property].map(|class| {
                            super::super::super::super::legacy_prefix_widening_proof(class)
                                .to_string()
                        });

                        assert_eq!(
                            observed,
                            [
                                "current unit contract prefixes tests::error::from::alpha and \
                                 tests::error::from::from::x to strict ancestor \
                                 tests::error::from::from and descendant \
                                 tests::error::from::from::x",
                                "current property contract prefixes \
                                 proptests::error::from::alpha and \
                                 proptests::error::from::from::x to strict ancestor \
                                 proptests::error::from::from and descendant \
                                 proptests::error::from::from::x",
                            ]
                        );
                    }
                }
            }
        }
    }

    /// The owner-qualified `Error` contracts added after the Stage 11 ledger.
    mod error {
        /// The `fmt::Display for Error` owner.
        mod fmt {
            /// The `Display` trait component.
            mod display {
                /// The `fmt` function contract.
                mod fmt {
                    use crate::evidence::json;
                    use crate::evidence::{Error, SchemaVersion};
                    use crate::model::contract::TestClass;
                    use crate::model::repository::Error as RepositoryError;

                    #[test]
                    fn renders_every_error_variant() {
                        let collision = super::super::super::super::legacy_owner_collision(
                            SchemaVersion::V10,
                            "process::Error",
                            "selection::Error",
                        )
                        .events()
                        .expect_err("the lossy schema must refuse");
                        let unit_widening = super::super::super::super::legacy_prefix_widening(
                            SchemaVersion::V10,
                            TestClass::Unit,
                        );
                        let property_widening = super::super::super::super::legacy_prefix_widening(
                            SchemaVersion::V10,
                            TestClass::Property,
                        );

                        assert_eq!(
                            Error::from(json::Error::EmptyKey).to_string(),
                            "evidence could not be composed: an object key must not be empty"
                        );
                        assert_eq!(
                            Error::UnsupportedSchemaVersion {
                                version: "16".to_owned(),
                            }
                            .to_string(),
                            "evidence schema version \"16\" is not supported by this build"
                        );
                        assert_eq!(
                            Error::LegacyExtendedOwner {
                                schema_version: SchemaVersion::V14
                            }
                            .to_string(),
                            "evidence schema 14 cannot represent reference or lifetime arguments"
                        );
                        assert_eq!(
                            Error::LegacyAllFunctions {
                                schema_version: SchemaVersion::V12
                            }
                            .to_string(),
                            "evidence schema 12 cannot represent all-functions selection"
                        );
                        assert_eq!(
                            Error::LegacyBinaryEntrypoint {
                                schema_version: SchemaVersion::V11
                            }
                            .to_string(),
                            "evidence schema 11 cannot represent binary-entrypoint contracts"
                        );
                        assert_eq!(
                            Error::IntegerOutOfRange {
                                domain: "generated function count",
                                value: 1,
                            }
                            .to_string(),
                            "generated function count 1 cannot fit the evidence integer carrier"
                        );
                        assert_eq!(
                            Error::ArtifactPath {
                                source: RepositoryError::TooLong {
                                    domain: "path",
                                    limit: 4,
                                    length: 5,
                                },
                            }
                            .to_string(),
                            "artifact presentation path could not be composed: path is 5 bytes, above the 4-byte limit"
                        );
                        assert_eq!(
                            collision.to_string(),
                            "evidence schema 10 projects distinct tasks \
                             model::<From<process::Error> for Error>::from#test and \
                             model::<From<selection::Error> for Error>::from#test to \
                             model::<From for Error>::from#test"
                        );
                        assert_eq!(
                            unit_widening.to_string(),
                            "evidence schema 10 projects current unit contract prefixes \
                             tests::error::from::alpha and tests::error::from::from::x to \
                             strict ancestor tests::error::from::from and descendant \
                             tests::error::from::from::x"
                        );
                        assert_eq!(
                            property_widening.to_string(),
                            "evidence schema 10 projects current property contract prefixes \
                             proptests::error::from::alpha and \
                             proptests::error::from::from::x to strict ancestor \
                             proptests::error::from::from and descendant \
                             proptests::error::from::from::x"
                        );
                    }
                }
            }
        }

        /// The `error::Error for Error` owner.
        #[expect(
            clippy::module_inception,
            reason = "the contract path mirrors the exact Rust source identity"
        )]
        mod error {
            /// The trait's `Error` component.
            #[expect(
                clippy::module_inception,
                reason = "the contract path mirrors the exact Rust source identity"
            )]
            mod error {
                /// The `source` function contract.
                mod source {
                    use crate::evidence::json;
                    use crate::evidence::{Error, SchemaVersion};
                    use crate::model::contract::TestClass;
                    use crate::model::repository::Error as RepositoryError;
                    use core::error::Error as _;

                    #[test]
                    fn exposes_only_underlying_error_sources() {
                        let collision = super::super::super::super::legacy_owner_collision(
                            SchemaVersion::V10,
                            "process::Error",
                            "selection::Error",
                        )
                        .events()
                        .expect_err("the lossy schema must refuse");
                        let widening = super::super::super::super::legacy_prefix_widening(
                            SchemaVersion::V10,
                            TestClass::Property,
                        );

                        let observed = [
                            Error::from(json::Error::EmptyKey),
                            Error::ArtifactPath {
                                source: RepositoryError::TooLong {
                                    domain: "path",
                                    limit: 4,
                                    length: 5,
                                },
                            },
                            Error::UnsupportedSchemaVersion {
                                version: "16".to_owned(),
                            },
                            Error::IntegerOutOfRange {
                                domain: "generated function count",
                                value: 1,
                            },
                            Error::LegacyExtendedOwner {
                                schema_version: SchemaVersion::V14,
                            },
                            collision,
                            widening,
                        ]
                        .map(|error| error.source().map(ToString::to_string));

                        assert_eq!(
                            observed,
                            [
                                Some("an object key must not be empty".to_owned()),
                                Some("path is 5 bytes, above the 4-byte limit".to_owned()),
                                None,
                                None,
                                None,
                                None,
                                None,
                            ]
                        );
                    }
                }
            }
        }
    }

    /// The `SchemaVersion` contracts.
    mod schema_version {
        /// The `SchemaVersion::parse` contract.
        mod parse {
            use crate::evidence::{Error, SchemaVersion};

            #[test]
            fn accepts_the_initial_version() {
                assert_eq!(SchemaVersion::parse("1"), Ok(SchemaVersion::V1));
            }

            #[test]
            fn accepts_the_terminal_evidence_version() {
                assert_eq!(SchemaVersion::parse("2"), Ok(SchemaVersion::V2));
            }

            #[test]
            fn accepts_the_taskless_failure_version() {
                assert_eq!(SchemaVersion::parse("3"), Ok(SchemaVersion::V3));
            }

            #[test]
            fn accepts_the_additive_run_phase_version() {
                assert_eq!(SchemaVersion::parse("4"), Ok(SchemaVersion::V4));
            }

            #[test]
            fn accepts_the_cargo_execution_inputs_version() {
                assert_eq!(SchemaVersion::parse("5"), Ok(SchemaVersion::V5));
            }

            #[test]
            fn accepts_the_complete_task_failure_version() {
                assert_eq!(SchemaVersion::parse("6"), Ok(SchemaVersion::V6));
            }

            #[test]
            fn accepts_the_structured_failure_identity_version() {
                assert_eq!(SchemaVersion::parse("7"), Ok(SchemaVersion::V7));
            }

            #[test]
            fn accepts_the_complete_pre_plan_provenance_version() {
                assert_eq!(SchemaVersion::parse("8"), Ok(SchemaVersion::V8));
            }

            #[test]
            fn accepts_the_composable_selection_version() {
                assert_eq!(SchemaVersion::parse("9"), Ok(SchemaVersion::V9));
            }

            #[test]
            fn accepts_the_mutation_applicability_version() {
                assert_eq!(SchemaVersion::parse("10"), Ok(SchemaVersion::V10));
            }

            #[test]
            fn accepts_the_generic_trait_owner_version() {
                assert_eq!(SchemaVersion::parse("11"), Ok(SchemaVersion::V11));
            }

            #[test]
            fn accepts_the_binary_entrypoint_version() {
                assert_eq!(SchemaVersion::parse("12"), Ok(SchemaVersion::V12));
            }

            #[test]
            fn accepts_the_exhaustive_inventory_version() {
                assert_eq!(SchemaVersion::parse("13"), Ok(SchemaVersion::V13));
            }

            #[test]
            fn accepts_the_combined_workflow_version() {
                assert_eq!(SchemaVersion::parse("14"), Ok(SchemaVersion::V14));
            }

            #[test]
            fn accepts_the_reference_lifetime_version() {
                assert_eq!(SchemaVersion::parse("15"), Ok(SchemaVersion::V15));
            }

            #[test]
            fn the_current_version_round_trips_through_its_rendering() {
                let rendered = SchemaVersion::CURRENT.to_string();
                assert_eq!(SchemaVersion::parse(&rendered), Ok(SchemaVersion::CURRENT));
            }

            #[test]
            fn fails_closed_on_a_newer_version() {
                assert_eq!(
                    SchemaVersion::parse("16"),
                    Err(Error::UnsupportedSchemaVersion {
                        version: "16".to_owned()
                    })
                );
            }

            #[test]
            fn fails_closed_on_an_older_version() {
                assert_eq!(
                    SchemaVersion::parse("0"),
                    Err(Error::UnsupportedSchemaVersion {
                        version: "0".to_owned()
                    })
                );
            }

            #[test]
            fn fails_closed_on_an_empty_version() {
                assert_eq!(
                    SchemaVersion::parse(""),
                    Err(Error::UnsupportedSchemaVersion {
                        version: String::new()
                    })
                );
            }

            #[test]
            fn fails_closed_on_a_decorated_version() {
                assert_eq!(
                    SchemaVersion::parse("1.0"),
                    Err(Error::UnsupportedSchemaVersion {
                        version: "1.0".to_owned()
                    })
                );
            }
        }

        /// The `SchemaVersion::number` contract.
        mod number {
            use crate::evidence::SchemaVersion;

            #[test]
            fn maps_every_supported_version_to_its_wire_number() {
                let versions = [
                    SchemaVersion::V1,
                    SchemaVersion::V2,
                    SchemaVersion::V3,
                    SchemaVersion::V4,
                    SchemaVersion::V5,
                    SchemaVersion::V6,
                    SchemaVersion::V7,
                    SchemaVersion::V8,
                    SchemaVersion::V9,
                    SchemaVersion::V10,
                    SchemaVersion::V11,
                    SchemaVersion::V12,
                    SchemaVersion::V13,
                    SchemaVersion::V14,
                    SchemaVersion::V15,
                ];

                let numbers = versions.map(SchemaVersion::number);

                assert_eq!(numbers, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
            }
        }
    }

    mod invocation_failure {
        use crate::evidence::{InvocationFailure, PlanlessFailure, PlanlessStage};
        use crate::failure::FailureClass;
        use crate::model::task::JobLimit;
        use core::num::NonZeroUsize;

        fn failure(all_functions: bool) -> InvocationFailure {
            InvocationFailure::new_selection(
                None,
                &[],
                all_functions,
                super::Mode::Test,
                JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                false,
                false,
                PlanlessFailure::refusal(
                    PlanlessStage::Discovery,
                    FailureClass::Contract,
                    "inventory refused",
                ),
                Vec::new(),
            )
        }

        mod new_selection {
            use crate::cli::Workflow;

            #[test]
            fn retains_the_complete_raw_target_request() {
                let evidence = super::failure(true);

                assert!(evidence.selector.is_none());
                assert!(evidence.functions.is_empty());
                assert!(evidence.all_functions);
                assert_eq!(evidence.workflow, Workflow::Test);
            }
        }

        mod new_workflow_selection {
            use crate::cli::Workflow;
            use crate::evidence::{
                InvocationFailure, PlanlessFailure, PlanlessStage, SchemaVersion,
            };
            use crate::failure::FailureClass;
            use crate::model::task::JobLimit;
            use core::num::NonZeroUsize;

            #[test]
            fn retains_combined_workflow_without_a_fabricated_run() {
                let failure = InvocationFailure::new_workflow_selection(
                    Some("HEAD"),
                    &[],
                    false,
                    Workflow::CoverageMutation,
                    JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                    false,
                    false,
                    PlanlessFailure::refusal(
                        PlanlessStage::Preflight,
                        FailureClass::Tooling,
                        "required probe refused",
                    ),
                    Vec::new(),
                );

                let event = failure
                    .event()
                    .expect("taskless evidence must compose")
                    .render();
                assert_eq!(failure.workflow, Workflow::CoverageMutation);
                assert!(event.contains("\"schema_version\":14"));
                assert!(event.contains("\"workflow\":\"coverage-mutation\""));
                assert!(!event.contains("\"run_id\""));
            }

            #[test]
            fn selects_v15_for_reference_query_provenance() {
                for query in [
                    "<TryFrom<&str> for Input>::try_from",
                    "<Borrow<'a> for Input>::borrow",
                ] {
                    let failure = InvocationFailure::new_workflow_selection(
                        Some("HEAD"),
                        &[query.to_owned()],
                        false,
                        Workflow::CoverageMutation,
                        JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                        false,
                        false,
                        PlanlessFailure::refusal(
                            PlanlessStage::Preflight,
                            FailureClass::Tooling,
                            "probe refused",
                        ),
                        Vec::new(),
                    );
                    assert_eq!(failure.schema_version, SchemaVersion::V15);
                    assert!(
                        failure
                            .event()
                            .expect("event must compose")
                            .render()
                            .contains("\"schema_version\":15")
                    );
                }
            }

            #[test]
            fn uses_the_current_schema_for_each_single_mode() {
                for (workflow, mode) in [
                    (Workflow::Test, "test"),
                    (Workflow::Coverage, "coverage"),
                    (Workflow::Mutation, "mutation"),
                ] {
                    let failure = InvocationFailure::new_workflow_selection(
                        Some("HEAD"),
                        &[],
                        false,
                        workflow,
                        JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                        false,
                        false,
                        PlanlessFailure::refusal(
                            PlanlessStage::Preflight,
                            FailureClass::Tooling,
                            "required probe refused",
                        ),
                        Vec::new(),
                    );
                    let event: serde_json::Value = serde_json::from_str(
                        &failure
                            .event()
                            .expect("taskless evidence must compose")
                            .render(),
                    )
                    .expect("the event must parse");

                    assert_eq!(failure.schema_version, SchemaVersion::CURRENT);
                    assert_eq!(failure.workflow, workflow);
                    assert_eq!(
                        event
                            .get("schema_version")
                            .and_then(serde_json::Value::as_u64),
                        Some(SchemaVersion::CURRENT.number())
                    );
                    assert_eq!(
                        event.get("mode").and_then(serde_json::Value::as_str),
                        Some(mode)
                    );
                    assert!(event.get("workflow").is_none());
                }
            }
        }

        mod event {
            use crate::cli::Workflow;
            use crate::evidence::{Error, SchemaVersion};
            use crate::model::repository::AbsolutePath;

            #[test]
            fn composes_the_exact_exhaustive_taskless_selection() {
                let event = super::failure(true)
                    .event()
                    .expect("the exhaustive taskless event must compose")
                    .render();

                assert!(event.contains("\"selection\":{\"kind\":\"all-functions\"}"));
                assert!(!event.contains("\"queries\""));
            }

            #[test]
            fn refuses_reference_query_provenance_in_frozen_schemas() {
                let mut evidence = super::failure(false);
                evidence.functions = vec!["<TryFrom<&str> for Input>::try_from".to_owned()];
                for number in SchemaVersion::V1.number()..SchemaVersion::V15.number() {
                    let schema_version = SchemaVersion::parse(&number.to_string())
                        .expect("the frozen schema must parse");
                    assert_eq!(
                        evidence
                            .clone()
                            .with_schema_version_for_test(schema_version)
                            .event(),
                        Err(Error::LegacyExtendedOwner { schema_version }),
                    );
                }
                evidence
                    .with_schema_version_for_test(SchemaVersion::V15)
                    .event()
                    .expect("the extended schema must compose");
            }

            #[test]
            fn refuses_exhaustive_selection_in_every_older_schema() {
                for number in 1..SchemaVersion::V13.number() {
                    let schema_version = SchemaVersion::parse(&number.to_string())
                        .expect("the legacy schema must parse");
                    let evidence =
                        super::failure(true).with_schema_version_for_test(schema_version);

                    assert_eq!(
                        evidence.event(),
                        Err(Error::LegacyAllFunctions { schema_version })
                    );
                }
            }

            #[test]
            fn preserves_queries_and_selector_in_exhaustive_selection() {
                let mut evidence = super::failure(true);
                evidence.functions = vec!["alpha".to_owned(), "beta".to_owned()];
                evidence.selector = Some("HEAD".to_owned());

                let event: serde_json::Value =
                    serde_json::from_str(&evidence.event().expect("event must compose").render())
                        .expect("event must parse");

                let expected: serde_json::Value = serde_json::from_str(
                    r#"{"kind":"all-functions","queries":["alpha","beta"],"selector":"HEAD"}"#,
                )
                .expect("the fixed selection must parse");
                assert_eq!(event.get("selection"), Some(&expected));
            }

            #[test]
            fn preserves_each_selection_shape_across_schemas() {
                for schema_version in [
                    SchemaVersion::V9,
                    SchemaVersion::V13,
                    SchemaVersion::V14,
                    SchemaVersion::V15,
                ] {
                    for (selector, functions, kind) in [
                        (Some("HEAD"), vec![], "change"),
                        (None, vec!["alpha"], "functions"),
                        (Some("HEAD"), vec!["alpha"], "changed-functions"),
                        (None, vec![], "missing"),
                    ] {
                        let mut evidence =
                            super::failure(false).with_schema_version_for_test(schema_version);
                        evidence.selector = selector.map(str::to_owned);
                        evidence.functions = functions.iter().map(ToString::to_string).collect();

                        let event: serde_json::Value = serde_json::from_str(
                            &evidence.event().expect("event must compose").render(),
                        )
                        .expect("event must parse");
                        let selection = event.get("selection").expect("selection must exist");
                        assert_eq!(
                            selection.get("kind").and_then(serde_json::Value::as_str),
                            Some(kind)
                        );
                        assert_eq!(
                            selection.get("queries"),
                            Some(&serde_json::to_value(functions).expect("queries must serialize"))
                        );
                        assert_eq!(
                            selection
                                .get("selector")
                                .and_then(serde_json::Value::as_str),
                            selector
                        );
                    }
                }
            }

            #[test]
            fn uses_the_top_level_selector_before_schema_nine() {
                for selector in [None, Some("HEAD")] {
                    let mut evidence =
                        super::failure(false).with_schema_version_for_test(SchemaVersion::V8);
                    evidence.selector = selector.map(str::to_owned);

                    let event: serde_json::Value = serde_json::from_str(
                        &evidence.event().expect("event must compose").render(),
                    )
                    .expect("event must parse");

                    assert_eq!(
                        event.get("selector").and_then(serde_json::Value::as_str),
                        Some(selector.unwrap_or_default())
                    );
                    assert!(event.get("selection").is_none());
                }
            }

            #[test]
            fn preserves_combined_workflow_and_retained_paths() {
                let mut evidence = super::failure(false);
                evidence.workflow = Workflow::CoverageMutation;
                evidence.retained_artifacts = [
                    AbsolutePath::parse("/tmp/z").expect("the path must parse"),
                    AbsolutePath::parse("/tmp/a").expect("the path must parse"),
                ]
                .into();

                let event: serde_json::Value =
                    serde_json::from_str(&evidence.event().expect("event must compose").render())
                        .expect("event must parse");
                let expected: serde_json::Value = serde_json::from_str(r#"["/tmp/a","/tmp/z"]"#)
                    .expect("the fixed paths must parse");

                assert_eq!(
                    event.get("workflow").and_then(serde_json::Value::as_str),
                    Some("coverage-mutation")
                );
                assert!(event.get("mode").is_none());
                assert_eq!(event.get("retained_artifacts"), Some(&expected));
            }
        }
    }

    mod run_selection {
        mod name {
            use crate::evidence::RunSelection;
            use crate::model::selector::Selector;

            #[test]
            fn names_every_closed_selection_shape() {
                let names = [
                    RunSelection::AllFunctions {
                        selected: Vec::new(),
                        excluded: Vec::new(),
                    }
                    .name(),
                    RunSelection::change(Selector::parse("HEAD").expect("the selector must parse"))
                        .name(),
                    RunSelection::Functions {
                        functions: Vec::new(),
                    }
                    .name(),
                    RunSelection::ChangedFunctions {
                        selector: Selector::parse("HEAD").expect("the selector must parse"),
                        functions: Vec::new(),
                    }
                    .name(),
                ];

                assert_eq!(
                    names,
                    ["all-functions", "change", "functions", "changed-functions"]
                );
            }
        }

        mod selector {
            use crate::evidence::RunSelection;
            use crate::model::selector::Selector;

            #[test]
            fn exposes_only_change_bearing_selectors() {
                let change =
                    RunSelection::change(Selector::parse("HEAD").expect("the selector must parse"));
                let all = RunSelection::AllFunctions {
                    selected: Vec::new(),
                    excluded: Vec::new(),
                };

                assert_eq!(change.selector().map(Selector::original), Some("HEAD"));
                assert!(all.selector().is_none());
            }
        }

        mod function_count {
            use crate::evidence::RunSelection;

            #[test]
            fn counts_selected_exhaustive_functions() {
                let selection = RunSelection::AllFunctions {
                    selected: vec![super::super::target("alpha"), super::super::target("beta")],
                    excluded: Vec::new(),
                };

                assert_eq!(selection.function_count(), 2);
            }
        }
    }

    /// The schema-V9 normalized target-selection contract.
    pub(in crate::evidence) mod selection_evidence {
        use super::super::coverage_claim;
        use super::{
            FunctionDisposition, Mode, Run, function_selection, inherent_owner, options, snapshot,
            target, task_with_owner, trait_owner,
        };
        use crate::discover::current::{AllFunctionSelection, ExcludedFunction, FunctionSelection};
        use crate::discover::spans::IndexedFunction;
        use crate::discover::targets::Discovery;
        use crate::evidence::json::{Key, KnownKey, Value};
        use crate::evidence::{RunSelection, SchemaVersion};
        use crate::failure::FailureClass;
        use crate::model::digest::Digest;
        use crate::model::function::{
            CfgActivity, ExplicitInputs, Owner, PredicateEvidence, TargetFunction, TargetSet,
            TraitPath, TypePath, Visibility,
        };
        use crate::model::selection::FunctionQuery;
        use crate::model::selector::Selector;
        use crate::model::task::{
            Diagnostic, Observation, RunSummary, Task, TaskFailure, TaskOutcome, TerminalState,
        };

        /// One run carrying an exact completed selection and outcomes.
        fn run_with_outcomes(selection: RunSelection, outcomes: Vec<TaskOutcome>) -> Run {
            Run::selected(
                selection,
                options(),
                RunSummary::from_outcomes(snapshot('a'), Mode::Test, outcomes)
                    .expect("the summary must build"),
            )
        }

        /// One empty run carrying an exact completed selection.
        pub(in crate::evidence) fn run(selection: RunSelection) -> Run {
            run_with_outcomes(selection, Vec::new())
        }

        /// Renders only the closed selection object from one summary event.
        fn rendered_at(schema_version: SchemaVersion, selection: RunSelection) -> String {
            let run = run(selection).with_schema_version_for_test(schema_version);
            let outcomes = run
                .wire_outcomes()
                .expect("the empty selection has an injective task order");
            run.summary_event(&outcomes, &mut coverage_claim)
                .expect("the selection summary must compose")
                .object()
                .get(&Key::from(KnownKey::Selection))
                .map(Value::render)
                .expect("schema V9 must carry selection")
        }

        /// Renders the current closed selection object from one summary event.
        fn rendered(selection: RunSelection) -> String {
            rendered_at(SchemaVersion::CURRENT, selection)
        }

        #[test]
        fn renders_exhaustive_current_inventory_without_fabricating_queries() {
            let selected = vec![target("alpha"), target("beta")];
            let discovery = Discovery::from_current(
                TargetSet::new(selected.clone()).expect("the fixture targets must build"),
                Vec::new(),
            );
            let all = AllFunctionSelection::for_test(discovery, selected, Vec::new());

            let rendered = rendered(RunSelection::AllFunctions {
                selected: all.selected,
                excluded: all.excluded,
            });
            let value: serde_json::Value =
                serde_json::from_str(&rendered).expect("the inventory must parse");

            assert_eq!(
                value.pointer("/kind").and_then(serde_json::Value::as_str),
                Some("all-functions")
            );
            assert_eq!(
                value
                    .pointer("/functions")
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::len),
                Some(2)
            );
            assert_eq!(
                value
                    .pointer("/exclusions")
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::len),
                Some(0)
            );
            assert!(value.get("queries").is_none());
        }

        #[test]
        fn renders_an_exact_inactive_exclusion() {
            let active = target("active");
            let inactive_target = target("inactive");
            let inactive = IndexedFunction::for_test(
                inactive_target.id().clone(),
                Visibility::PrivateImplementation,
                CfgActivity::Inactive {
                    predicate: PredicateEvidence::new("#[cfg(windows)]")
                        .expect("the predicate must build"),
                },
                0..32,
                1,
                ExplicitInputs::Present,
            );
            let discovery = Discovery::from_current(
                TargetSet::new(vec![active.clone()]).expect("the target must build"),
                Vec::new(),
            );
            let all = AllFunctionSelection::for_test(
                discovery,
                vec![active],
                vec![ExcludedFunction::for_test(
                    inactive,
                    PredicateEvidence::new("#[cfg(windows)]").expect("the predicate must build"),
                )],
            );

            let rendered = rendered(RunSelection::AllFunctions {
                selected: all.selected,
                excluded: all.excluded,
            });
            let value: serde_json::Value =
                serde_json::from_str(&rendered).expect("the inventory must parse");
            let exclusions = value
                .pointer("/exclusions")
                .and_then(serde_json::Value::as_array)
                .expect("the exclusions must exist");

            assert_eq!(exclusions.len(), 1);
            let inactive_exclusion = exclusions
                .first()
                .expect("the inactive exclusion must exist");
            assert_eq!(
                inactive_exclusion
                    .pointer("/reason")
                    .and_then(serde_json::Value::as_str),
                Some("cfg-inactive")
            );
            assert_eq!(
                inactive_exclusion
                    .pointer("/predicate")
                    .and_then(serde_json::Value::as_str),
                Some("#[cfg(windows)]")
            );
        }

        #[test]
        fn renders_one_function_only_resolution() {
            let selected =
                function_selection(&[("model::alpha", "alpha", FunctionDisposition::Selected)]);

            let observed = rendered(RunSelection::functions(&selected));

            assert_eq!(
                observed,
                "{\"kind\":\"functions\",\"queries\":[{\"disposition\":\"selected\",\
                 \"original\":\"model::alpha\",\"target\":{\"cargo_target\":\
                 \"rust-test-isolator\",\"file\":\"src/lib.rs\",\"function_kind\":\
                 \"free-function\",\"module_path\":\"model\",\"name\":\"alpha\",\
                 \"owner\":{\"kind\":\"free\"},\"package\":\"rust-test-isolator\",\
                 \"span_end\":32,\"span_start\":0,\"target_kind\":\"lib\",\
                 \"visibility\":\"public\"}}]}"
            );
        }

        #[test]
        fn renders_changed_functions_with_normalized_selector_and_dispositions() {
            let selected = function_selection(&[
                ("model::alpha", "alpha", FunctionDisposition::Selected),
                ("model::beta", "beta", FunctionDisposition::OutsideChange),
            ]);
            let selector = Selector::parse("main..").expect("the selector must parse");

            let observed = rendered(RunSelection::changed_functions(selector, &selected));

            assert!(observed.contains("\"kind\":\"changed-functions\""));
            assert!(observed.contains("\"disposition\":\"selected\""));
            assert!(observed.contains("\"disposition\":\"outside-change\""));
            assert!(observed.contains(
                "\"selector\":{\"normalized\":{\"kind\":\"base-to-head\",\
                 \"start\":\"main\"},\"original\":\"main..\"}"
            ));
        }

        #[test]
        fn v10_retains_caller_query_order_when_target_order_differs() {
            let selected = function_selection(&[
                ("model::beta", "beta", FunctionDisposition::Selected),
                (
                    "rust-test-isolator/lib:rust-test-isolator/model::alpha",
                    "alpha",
                    FunctionDisposition::Selected,
                ),
            ]);

            let rendered = rendered_at(SchemaVersion::V10, RunSelection::functions(&selected));
            let value: serde_json::Value =
                serde_json::from_str(&rendered).expect("the selection must parse");
            let originals = value
                .pointer("/queries")
                .and_then(serde_json::Value::as_array)
                .expect("the query array must exist")
                .iter()
                .map(|query| {
                    query
                        .pointer("/original")
                        .and_then(serde_json::Value::as_str)
                        .expect("the original query must exist")
                })
                .collect::<Vec<_>>();

            assert_eq!(
                originals,
                [
                    "model::beta",
                    "rust-test-isolator/lib:rust-test-isolator/model::alpha"
                ]
            );
            assert_eq!(
                Digest::of_bytes(rendered.as_bytes()).to_string(),
                "7f5071ac8961497eab3d1d481e6b0987"
            );
        }

        #[test]
        fn every_current_event_carries_the_same_selection_object() {
            let selected =
                function_selection(&[("model::alpha", "alpha", FunctionDisposition::Selected)]);
            let run = run(RunSelection::functions(&selected));

            let selections = run
                .events()
                .expect("the events must compose")
                .into_iter()
                .map(|event| {
                    event
                        .object()
                        .get(&Key::from(KnownKey::Selection))
                        .map(Value::render)
                        .expect("every current event must carry selection")
                })
                .collect::<Vec<_>>();

            assert_eq!(selections, [rendered(RunSelection::functions(&selected))]);
            assert_eq!(run.schema_version(), SchemaVersion::V13);
        }

        #[test]
        fn original_query_spelling_does_not_change_run_identity() {
            let short =
                function_selection(&[("model::alpha", "alpha", FunctionDisposition::Selected)]);
            let full = function_selection(&[(
                "rust-test-isolator/lib:rust-test-isolator/model::alpha",
                "alpha",
                FunctionDisposition::Selected,
            )]);

            let short_id = run(RunSelection::functions(&short)).run_id();
            let full_id = run(RunSelection::functions(&full)).run_id();

            assert_eq!(short_id, full_id);
        }

        #[test]
        fn disposition_and_resolved_identity_change_run_identity() {
            let selected =
                function_selection(&[("model::alpha", "alpha", FunctionDisposition::Selected)]);
            let outside = function_selection(&[(
                "model::alpha",
                "alpha",
                FunctionDisposition::OutsideChange,
            )]);
            let other =
                function_selection(&[("model::beta", "beta", FunctionDisposition::OutsideChange)]);

            assert_ne!(
                run(RunSelection::functions(&selected)).run_id(),
                run(RunSelection::functions(&outside)).run_id()
            );
            assert_ne!(
                run(RunSelection::functions(&outside)).run_id(),
                run(RunSelection::functions(&other)).run_id()
            );
        }

        #[test]
        fn method_owner_coordinates_enter_the_run_identity() {
            let inherent = task_with_owner("run", inherent_owner()).target().clone();
            let trait_method = task_with_owner("run", trait_owner()).target().clone();
            let selection = |query: &str, target: TargetFunction| {
                FunctionSelection::for_test(
                    Discovery::from_current(
                        TargetSet::new(vec![target.clone()]).expect("one method target must build"),
                        Vec::new(),
                    ),
                    vec![(
                        FunctionQuery::parse_query(query).expect("the method query must parse"),
                        target,
                        FunctionDisposition::Selected,
                    )],
                )
            };
            let inherent_selection = selection("model::Worker::run", inherent);
            let trait_selection = selection("model::<Execute for Worker>::run", trait_method);

            let inherent_id = run(RunSelection::functions(&inherent_selection)).run_id();
            let trait_id = run(RunSelection::functions(&trait_selection)).run_id();

            assert_ne!(inherent_id, trait_id);
        }

        #[test]
        fn v11_adds_generic_trait_identity_without_changing_v10_selection() {
            let target = task_with_owner(
                "from",
                Owner::Trait {
                    trait_path: TraitPath::parse("From<process::Error>")
                        .expect("the generic trait path must parse"),
                    type_path: TypePath::parse("Error").expect("the type path must parse"),
                },
            )
            .target()
            .clone();
            let selected = FunctionSelection::for_test(
                Discovery::from_current(
                    TargetSet::new(vec![target.clone()]).expect("one target must build"),
                    Vec::new(),
                ),
                vec![(
                    FunctionQuery::parse_query("model::<From<process::Error> for Error>::from")
                        .expect("the generic trait query must parse"),
                    target,
                    FunctionDisposition::Selected,
                )],
            );

            let observed = [SchemaVersion::V10, SchemaVersion::V11].map(|version| {
                let selector = Selector::parse("HEAD").expect("the selector must parse");
                let rendered = rendered_at(
                    version,
                    RunSelection::changed_functions(selector, &selected),
                );
                let value: serde_json::Value =
                    serde_json::from_str(&rendered).expect("the selection must parse");
                value
                    .pointer("/queries/0/target/owner/trait_path")
                    .and_then(serde_json::Value::as_str)
                    .expect("the trait path must exist")
                    .to_owned()
            });

            assert_eq!(
                observed,
                ["From".to_owned(), "From<process::Error>".to_owned()]
            );
        }

        #[test]
        fn v11_retains_nested_trait_identity_across_selection_and_run_identity() {
            let case = |trait_path: &str| {
                let target = task_with_owner(
                    "try_from",
                    Owner::Trait {
                        trait_path: TraitPath::parse(trait_path)
                            .expect("the nested trait path must parse"),
                        type_path: TypePath::parse("Workflow")
                            .expect("the implementing type path must parse"),
                    },
                )
                .target()
                .clone();
                let query = format!("model::<{trait_path} for Workflow>::try_from");
                FunctionSelection::for_test(
                    Discovery::from_current(
                        TargetSet::new(vec![target.clone()]).expect("one nested target must build"),
                        Vec::new(),
                    ),
                    vec![(
                        FunctionQuery::parse_query(&query)
                            .expect("the nested trait query must parse"),
                        target,
                        FunctionDisposition::Selected,
                    )],
                )
            };
            let dag = case("TryFrom<Dag<NestedWorkflow<T>>>");
            let raw = case("TryFrom<RawWorkflow<T>>");
            let selector = || Selector::parse("HEAD").expect("the selector must parse");

            let dag_v10 = run(RunSelection::changed_functions(selector(), &dag))
                .with_schema_version_for_test(SchemaVersion::V10);
            let raw_v10 = run(RunSelection::changed_functions(selector(), &raw))
                .with_schema_version_for_test(SchemaVersion::V10);
            let dag_v11 = run(RunSelection::changed_functions(selector(), &dag))
                .with_schema_version_for_test(SchemaVersion::V11);
            let raw_v11 = run(RunSelection::changed_functions(selector(), &raw))
                .with_schema_version_for_test(SchemaVersion::V11);

            assert_eq!(dag_v10.run_id(), raw_v10.run_id());
            assert_ne!(dag_v11.run_id(), raw_v11.run_id());

            let rendered = dag_v11.render().expect("the nested selection must render");
            let summary: serde_json::Value = serde_json::from_str(
                rendered
                    .lines()
                    .last()
                    .expect("the summary event must exist"),
            )
            .expect("the summary must parse");
            assert_eq!(
                summary.pointer("/selection/queries/0/target/owner/trait_path"),
                Some(&serde_json::Value::String(
                    "TryFrom<Dag<NestedWorkflow<T>>>".to_owned()
                ))
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one exact V10/V11 golden keeps every schema-sensitive coordinate together"
        )]
        fn v10_freezes_every_generic_owner_coordinate_and_v11_retains_each_argument() {
            let case = |argument: &str| {
                let trait_path = format!("From<{argument}>");
                let task = task_with_owner(
                    "from",
                    Owner::Trait {
                        trait_path: TraitPath::parse(&trait_path)
                            .expect("the generic trait path must parse"),
                        type_path: TypePath::parse("Error").expect("the type path must parse"),
                    },
                );
                let target = task.target().clone();
                let query = format!("model::<{trait_path} for Error>::from");
                let selected = FunctionSelection::for_test(
                    Discovery::from_current(
                        TargetSet::new(vec![target.clone()]).expect("one target must build"),
                        Vec::new(),
                    ),
                    vec![(
                        FunctionQuery::parse_query(&query)
                            .expect("the generic trait query must parse"),
                        target,
                        FunctionDisposition::Selected,
                    )],
                );
                (selected, task)
            };
            let document = |version, argument| {
                let (selected, task): (FunctionSelection, Task) = case(argument);
                let selector = Selector::parse("HEAD").expect("the selector must parse");
                let run = run_with_outcomes(
                    RunSelection::changed_functions(selector, &selected),
                    vec![TaskOutcome {
                        task,
                        state: TerminalState::Failed {
                            observation: Observation::blank(),
                            failure: TaskFailure::ZeroTestsSelected,
                        },
                    }],
                )
                .with_schema_version_for_test(version);
                let run_id = run.run_id().to_string();
                let events = run
                    .render()
                    .expect("the versioned evidence must render")
                    .lines()
                    .map(|line| {
                        serde_json::from_str::<serde_json::Value>(line)
                            .expect("the event must parse")
                    })
                    .collect::<Vec<_>>();
                let task_event = events.first().expect("the task event must exist");
                let summary = events.last().expect("the summary must exist");
                let text = |value: &serde_json::Value, pointer: &str| {
                    value
                        .pointer(pointer)
                        .and_then(serde_json::Value::as_str)
                        .expect("the string coordinate must exist")
                        .to_owned()
                };
                let coordinates = [
                    text(task_event, "/selection/queries/0/target/owner/trait_path"),
                    text(task_event, "/target"),
                    text(task_event, "/task_id"),
                    text(task_event, "/failure/target"),
                    text(task_event, "/target_detail/owner/trait_path"),
                    text(task_event, "/contracts/0/prefix"),
                    text(task_event, "/contracts/1/prefix"),
                    text(summary, "/tasks/0/task_id"),
                ];
                (run_id, coordinates)
            };

            let (v10_process_id, v10) = document(SchemaVersion::V10, "process::Error");
            let (v10_selection_id, _v10_selection) =
                document(SchemaVersion::V10, "selection::Error");
            let (v11_process_id, v11) = document(SchemaVersion::V11, "process::Error");
            let (v11_selection_id, _v11_selection) =
                document(SchemaVersion::V11, "selection::Error");

            assert_eq!(
                v10,
                [
                    "From",
                    "model::<From for Error>::from",
                    "model::<From for Error>::from#test",
                    "model::<From for Error>::from",
                    "From",
                    "model::tests::error::from::from",
                    "model::proptests::error::from::from",
                    "model::<From for Error>::from#test",
                ]
            );
            assert_eq!(
                v11,
                [
                    "From<process::Error>",
                    "model::<From<process::Error> for Error>::from",
                    "model::<From<process::Error> for Error>::from#test",
                    "model::<From<process::Error> for Error>::from",
                    "From<process::Error>",
                    "model::tests::error::from::process::error",
                    "model::proptests::error::from::process::error",
                    "model::<From<process::Error> for Error>::from#test",
                ]
            );
            assert_eq!(v10_process_id, v10_selection_id);
            assert_ne!(v11_process_id, v11_selection_id);
        }

        /// Runs the complete legacy-order compatibility assertion.
        #[expect(
            clippy::too_many_lines,
            reason = "one two-target golden freezes projected ordering across every nested coordinate"
        )]
        pub(super) fn assert_v10_projects_before_canonicalizing_generic_targets() {
            let case = |type_path: &str, argument: &str| {
                let trait_path = format!("From<{argument}>");
                let task = task_with_owner(
                    "from",
                    Owner::Trait {
                        trait_path: TraitPath::parse(&trait_path)
                            .expect("the generic trait path must parse"),
                        type_path: TypePath::parse(type_path)
                            .expect("the implementing type path must parse"),
                    },
                );
                let target = task.target().clone();
                let query = format!("model::<{trait_path} for {type_path}>::from");
                (query, target, task)
            };
            let (a_query, a_target, a_task) = case("A", "z::Error");
            let (z_query, z_target, z_task) = case("Z", "a::Error");
            let selected = FunctionSelection::for_test(
                Discovery::from_current(
                    TargetSet::new(vec![a_target.clone(), z_target.clone()])
                        .expect("the distinct generic targets must build"),
                    Vec::new(),
                ),
                vec![
                    (
                        FunctionQuery::parse_query(&a_query)
                            .expect("the first generic query must parse"),
                        a_target,
                        FunctionDisposition::Selected,
                    ),
                    (
                        FunctionQuery::parse_query(&z_query)
                            .expect("the second generic query must parse"),
                        z_target,
                        FunctionDisposition::Selected,
                    ),
                ],
            );
            let render = |version| {
                let selector = Selector::parse("HEAD").expect("the selector must parse");
                let run = run_with_outcomes(
                    RunSelection::changed_functions(selector, &selected),
                    vec![
                        TaskOutcome {
                            task: a_task.clone(),
                            state: TerminalState::Failed {
                                observation: Observation::blank(),
                                failure: TaskFailure::ZeroTestsSelected,
                            },
                        },
                        TaskOutcome {
                            task: z_task.clone(),
                            state: TerminalState::Refused {
                                class: FailureClass::Tooling,
                                detail: Diagnostic::new("the runner refused")
                                    .expect("the diagnostic must build"),
                            },
                        },
                    ],
                )
                .with_schema_version_for_test(version);
                let run_id = run.run_id().to_string();
                let document = run.render().expect("the evidence must render");
                let document_digest = Digest::of_bytes(document.as_bytes()).to_string();
                let events = document
                    .lines()
                    .map(|line| {
                        serde_json::from_str::<serde_json::Value>(line)
                            .expect("the event must parse")
                    })
                    .collect::<Vec<_>>();
                let (summary, task_events) = events
                    .split_last()
                    .expect("the summary event must exist after task events");
                assert_eq!(task_events.len(), 2);
                let strings = |values: Vec<&serde_json::Value>, pointer: &str| {
                    values
                        .into_iter()
                        .map(|value| {
                            value
                                .pointer(pointer)
                                .and_then(serde_json::Value::as_str)
                                .expect("the string coordinate must exist")
                                .to_owned()
                        })
                        .collect::<Vec<_>>()
                };
                let selection_types = strings(
                    task_events
                        .first()
                        .expect("the first task event must exist")
                        .pointer("/selection/queries")
                        .and_then(serde_json::Value::as_array)
                        .expect("the selected queries must exist")
                        .iter()
                        .collect(),
                    "/target/owner/type_path",
                );
                let event_targets = strings(task_events.iter().collect(), "/target");
                let summary_tasks = strings(
                    summary
                        .pointer("/tasks")
                        .and_then(serde_json::Value::as_array)
                        .expect("the summary tasks must exist")
                        .iter()
                        .collect(),
                    "/task_id",
                );
                let nested_traits = strings(
                    task_events.iter().collect(),
                    "/failure/target_detail/owner/trait_path",
                );
                let nested_contracts =
                    strings(task_events.iter().collect(), "/failure/contracts/0/prefix");
                (
                    run_id,
                    document_digest,
                    selection_types,
                    event_targets,
                    summary_tasks,
                    nested_traits,
                    nested_contracts,
                )
            };

            let v10 = render(SchemaVersion::V10);
            let v11 = render(SchemaVersion::V11);

            assert_eq!(v10.0, "b92a78becb24e9bc944dbf3ba5ea987e");
            assert_eq!(v10.1, "28a0b57c0cc785f40f89e024a44c7680");
            assert_eq!(v10.2, ["A", "Z"]);
            assert_eq!(
                v10.3,
                ["model::<From for A>::from", "model::<From for Z>::from"]
            );
            assert_eq!(
                v10.4,
                [
                    "model::<From for A>::from#test",
                    "model::<From for Z>::from#test"
                ]
            );
            assert_eq!(v10.5, ["From", "From"]);
            assert_eq!(
                v10.6,
                ["model::tests::a::from::from", "model::tests::z::from::from"]
            );
            assert_eq!(v11.2, ["A", "Z"]);
            assert_eq!(
                v11.3,
                [
                    "model::<From<a::Error> for Z>::from",
                    "model::<From<z::Error> for A>::from"
                ]
            );
            assert_eq!(
                v11.4,
                [
                    "model::<From<a::Error> for Z>::from#test",
                    "model::<From<z::Error> for A>::from#test"
                ]
            );
            assert_eq!(v11.5, ["From<a::Error>", "From<z::Error>"]);
            assert_eq!(
                v11.6,
                [
                    "model::tests::z::from::a::error",
                    "model::tests::a::from::z::error"
                ]
            );
        }
    }

    /// The `PlanlessChildStage::child_planless_stage` contract.
    mod planless_child_stage {
        mod child_planless_stage {
            use crate::evidence::{PlanlessChildStage, PlanlessStage};

            #[test]
            fn projects_each_child_stage_into_the_public_stage_domain() {
                let stages = [
                    PlanlessChildStage::Metadata,
                    PlanlessChildStage::Probe,
                    PlanlessChildStage::ContractMapping,
                ];

                let projected = stages.map(PlanlessChildStage::child_planless_stage);

                assert_eq!(
                    projected,
                    [
                        PlanlessStage::Metadata,
                        PlanlessStage::Probe,
                        PlanlessStage::ContractMapping,
                    ]
                );
            }
        }
    }

    /// The `PlanlessGitStage::planless` contract.
    mod planless_git_stage {
        mod planless {
            use crate::evidence::{PlanlessGitStage, PlanlessStage};

            #[test]
            fn projects_each_git_stage_into_the_public_stage_domain() {
                let stages = [
                    PlanlessGitStage::Preflight,
                    PlanlessGitStage::Resolve,
                    PlanlessGitStage::Discovery,
                ];

                let projected = stages.map(PlanlessGitStage::planless);

                assert_eq!(
                    projected,
                    [
                        PlanlessStage::Preflight,
                        PlanlessStage::Resolve,
                        PlanlessStage::Discovery,
                    ]
                );
            }
        }
    }

    /// The `PlanlessStage::stage_name` contract.
    mod stage_name {
        use crate::evidence::PlanlessStage;

        #[test]
        fn names_every_ordinary_pre_plan_stage_exactly() {
            let stages = [
                PlanlessStage::Selector,
                PlanlessStage::Preflight,
                PlanlessStage::Resolve,
                PlanlessStage::Discovery,
                PlanlessStage::Metadata,
                PlanlessStage::Probe,
                PlanlessStage::ContractMapping,
                PlanlessStage::Planning,
                PlanlessStage::MutationListing,
            ];

            let names = stages.map(PlanlessStage::stage_name);

            assert_eq!(
                names,
                [
                    "selector",
                    "preflight",
                    "resolve",
                    "discovery",
                    "metadata",
                    "probe",
                    "contract_mapping",
                    "planning",
                    "mutation_listing",
                ]
            );
        }
    }

    /// The `PlanlessFailure::cause` contract.
    mod cause {
        use crate::evidence::{PlanlessCause, PlanlessFailure, PlanlessStage};
        use crate::failure::FailureClass;

        #[test]
        fn ordinary_refusal_has_an_open_cause() {
            let failure = PlanlessFailure::refusal(
                PlanlessStage::Planning,
                FailureClass::Contract,
                "plan refused",
            );

            let cause = failure.cause();

            assert_eq!(cause, PlanlessCause::Open);
        }
    }

    /// The `InvocationFailure::render` contract.
    pub(super) mod render {
        use crate::cli::Mode;
        use crate::evidence::json::{Key, Value};
        use crate::evidence::{
            ArtifactRequestPresentation, CompletedChildPresentation, GitAcquisitionPresentation,
            GitCallPresentation, GitInvocationPresentation, GitProjectionPresentation,
            GitSourceAcquisitionPresentation, InvocationFailure, ListingKindPresentation,
            PlanlessCancellationCause, PlanlessChildStage, PlanlessFailure, PlanlessGitStage,
            PlanlessStage, SchemaVersion, SourceAcquisitionPresentation,
        };
        use crate::failure::FailureClass;
        use crate::model::repository::AbsolutePath;
        use crate::model::task::{Capture, FailedExit, JobLimit, Observation};
        use crate::process::{ChildRequest, ChildResult, Completion, StdoutCapture};
        use core::num::{NonZeroU8, NonZeroU64, NonZeroUsize};
        use std::path::PathBuf;
        use std::sync::Once;

        /// One presentation-only child request.
        pub(in crate::evidence) fn child_request() -> ChildRequest {
            ChildRequest {
                program: "rustc".to_owned(),
                arguments: vec!["--version".to_owned()],
                directory: PathBuf::from("/repo"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Structured,
            }
        }

        /// One successful, constructively reaped child presentation.
        pub(in crate::evidence) fn child_result() -> ChildResult {
            ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::captured(
                    Capture::new("", 0).expect("the empty stdout fixture must build"),
                    Capture::new("", 0).expect("the empty stderr fixture must build"),
                ),
            }
        }

        /// Distinct completed requests in their actual issue order.
        pub(in crate::evidence) fn prior_children(count: usize) -> Vec<CompletedChildPresentation> {
            (0..count)
                .map(|index| {
                    let mut request = child_request();
                    request.program = format!("prior-{index}");
                    let mut result = child_with_stdout(&format!("prior-output-{index}"));
                    result.completion = Completion::Succeeded;
                    CompletedChildPresentation::new(request, result)
                })
                .collect()
        }

        /// Complete expected prior frames arranged without the production renderers.
        pub(in crate::evidence) fn expected_prior_children(count: usize) -> Vec<serde_json::Value> {
            (0..count).map(|index| {
                let length = format!("prior-output-{index}").len();
                let document = format!(r#"{{"request":{{"program":"prior-{index}","arguments":["--version"],"directory":"/repo","environment":[],"stdout_capture":"structured"}},"child":{{"completion":{{"kind":"succeeded"}},"stdout":{{"retained":"prior-output-{index}","total_bytes":{length},"truncated":false}},"stderr":{{"retained":"","total_bytes":0,"truncated":false}}}}}}"#);
                serde_json::from_str(&document).expect("independently arranged complete prior frame")
            }).collect()
        }

        /// One nonempty bounded observation with a distinctive terminal exit.
        pub(in crate::evidence) fn child_with_stdout(stdout: &str) -> ChildResult {
            ChildResult {
                completion: Completion::Failed {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(9).expect("nonzero exit"),
                    },
                },
                observation: Observation::captured(
                    Capture::new(
                        stdout,
                        u64::try_from(stdout.len()).expect("bounded fixture"),
                    )
                    .expect("stdout capture"),
                    Capture::empty(),
                ),
            }
        }

        /// One taskless invocation around the supplied bounded failure.
        fn invocation(failure: PlanlessFailure) -> InvocationFailure {
            InvocationFailure::for_test(
                "HEAD",
                Mode::Mutation,
                JobLimit::new(NonZeroUsize::new(1).expect("one is non-zero"))
                    .expect("one job must be valid"),
                false,
                false,
                failure,
                Vec::new(),
            )
            .with_schema_version_for_test(SchemaVersion::V8)
        }

        /// One exactly rendered top-level event field.
        fn field(evidence: &InvocationFailure, name: &str) -> String {
            evidence
                .event()
                .expect("the taskless fixture must compose")
                .object()
                .get(&Key::parse(name).expect("the field name must parse"))
                .map(Value::render)
                .expect("the field must exist")
        }

        #[test]
        fn child_cancellation_stage_domain_is_exact() {
            let stages = PlanlessChildStage::every();
            let projected = stages.map(PlanlessChildStage::child_planless_stage);

            assert_eq!(
                stages,
                [
                    PlanlessChildStage::Metadata,
                    PlanlessChildStage::Probe,
                    PlanlessChildStage::ContractMapping,
                ]
            );
            assert_eq!(
                projected,
                [
                    PlanlessStage::Metadata,
                    PlanlessStage::Probe,
                    PlanlessStage::ContractMapping,
                ]
            );
        }

        #[test]
        fn ordinary_pre_plan_stage_names_are_exact() {
            assert_eq!(
                [
                    PlanlessStage::Selector,
                    PlanlessStage::Preflight,
                    PlanlessStage::Resolve,
                    PlanlessStage::Discovery,
                    PlanlessStage::Metadata,
                    PlanlessStage::Probe,
                    PlanlessStage::ContractMapping,
                    PlanlessStage::Planning,
                    PlanlessStage::MutationListing,
                ]
                .map(PlanlessStage::stage_name),
                [
                    "selector",
                    "preflight",
                    "resolve",
                    "discovery",
                    "metadata",
                    "probe",
                    "contract_mapping",
                    "planning",
                    "mutation_listing",
                ]
            );
        }

        #[test]
        fn git_projection_names_are_exact() {
            assert_eq!(
                [
                    GitProjectionPresentation::Command,
                    GitProjectionPresentation::Snapshot,
                    GitProjectionPresentation::Resolve,
                    GitProjectionPresentation::Normalize,
                    GitProjectionPresentation::SourceRead,
                ]
                .map(GitProjectionPresentation::name),
                ["command", "snapshot", "resolve", "normalize", "source_read"]
            );
        }

        #[test]
        fn v7_renders_one_open_post_child_refusal_as_exact_jsonl() {
            let failure = PlanlessFailure::child_refusal(
                PlanlessChildStage::Probe,
                child_request(),
                FailureClass::Contract,
                "inventory mapping refused",
                child_result(),
            );

            let rendered = invocation(failure)
                .with_schema_version_for_test(SchemaVersion::V7)
                .render()
                .expect("the frozen V7 evidence must compose");

            assert_eq!(
                rendered,
                "{\"event\":\"invocation_failure\",\"fail_fast\":false,\
                 \"failure\":{\"cause\":\"open\",\"child\":{\"completion\":{\"kind\":\
                 \"succeeded\"},\"stderr\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false},\"stdout\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false}},\"class\":\"contract\",\"detail\":\
                 \"inventory mapping refused\",\"kind\":\"child_refusal\",\"request\":{\
                 \"arguments\":[\"--version\"],\"directory\":\"/repo\",\"environment\":[],\
                 \"program\":\"rustc\",\"stdout_capture\":\"structured\"},\"stage\":\"probe\"},\
                 \"jobs\":1,\"mode\":\"mutation\",\"phase\":\"pre_plan\",\
                 \"retained_artifacts\":[],\"schema_version\":7,\"selector\":\"HEAD\",\
                 \"termination\":\"failed\",\"verbose\":false}\n"
            );
        }

        #[test]
        fn v8_renders_every_causal_completed_child_without_singular_root_fields() {
            let first = CompletedChildPresentation::new(child_request(), child_result());
            let mut second_request = child_request();
            second_request.program = "cargo".to_owned();
            second_request.arguments = vec!["metadata".to_owned()];
            let second = CompletedChildPresentation::new(second_request, child_result());
            let failure = PlanlessFailure::causal_child_refusal(
                PlanlessChildStage::Probe,
                first,
                vec![second],
                FailureClass::Contract,
                "configuration mismatch",
            );

            assert_eq!(
                field(&invocation(failure), "failure"),
                "{\"cause\":\"open\",\"children\":[{\"child\":{\"completion\":{\"kind\":\
                 \"succeeded\"},\"stderr\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false},\"stdout\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false}},\"request\":{\"arguments\":[\"--version\"],\
                 \"directory\":\"/repo\",\"environment\":[],\"program\":\"rustc\",\
                 \"stdout_capture\":\"structured\"}},{\"child\":{\"completion\":{\"kind\":\
                 \"succeeded\"},\"stderr\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false},\"stdout\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false}},\"request\":{\"arguments\":[\"metadata\"],\
                 \"directory\":\"/repo\",\"environment\":[],\"program\":\"cargo\",\
                 \"stdout_capture\":\"structured\"}}],\"class\":\"contract\",\"detail\":\
                 \"configuration mismatch\",\"kind\":\"child_refusal\",\"stage\":\"probe\"}"
            );
        }

        #[test]
        fn v8_renders_one_completed_git_refusal() {
            let request = ArtifactRequestPresentation::for_test(
                child_request(),
                AbsolutePath::parse("/owned/git-output").expect("the output fixture must parse"),
                NonZeroU64::new(64).expect("the limit is non-zero"),
            );
            let failure = PlanlessFailure::git_refusal(
                PlanlessGitStage::Resolve,
                GitInvocationPresentation::Repository {
                    arguments: vec!["rev-parse".to_owned(), "HEAD".to_owned()],
                },
                GitProjectionPresentation::Resolve,
                request,
                FailureClass::Repository,
                "revision projection refused",
                child_result(),
                8,
            );

            let rendered = field(&invocation(failure), "failure");

            assert!(rendered.contains("\"kind\":\"git_refusal\""));
            assert!(rendered.contains("\"projection\":\"resolve\""));
            assert!(rendered.contains("\"written_bytes\":8"));
        }

        #[test]
        fn v7_renders_legacy_git_source_and_listing_refusals() {
            let artifact = |output: &str| {
                ArtifactRequestPresentation::for_test(
                    child_request(),
                    AbsolutePath::parse(output).expect("the output fixture must parse"),
                    NonZeroU64::new(64).expect("the limit is non-zero"),
                )
            };
            let acquisition = |file: &str, output: &str| {
                GitAcquisitionPresentation::new(
                    file.to_owned(),
                    SourceAcquisitionPresentation::Present,
                    GitInvocationPresentation::Repository {
                        arguments: vec!["cat-file".to_owned(), "blob".to_owned()],
                    },
                    artifact(output),
                    child_result(),
                    8,
                )
            };
            let source = PlanlessFailure::git_source_refusal(
                PlanlessGitStage::Discovery,
                GitProjectionPresentation::SourceRead,
                acquisition("src/alpha.rs", "/owned/alpha"),
                acquisition("src/beta.rs", "/owned/beta"),
                Vec::new(),
                FailureClass::Repository,
                "source projection refused",
            );
            let listing = PlanlessFailure::listing_refusal(
                ListingKindPresentation::Global,
                artifact("/owned/global.json"),
                FailureClass::Contract,
                "listing projection refused",
                child_result(),
                8,
            );

            let source_rendered = field(&invocation(source), "failure");
            let listing_rendered = field(&invocation(listing), "failure");

            assert!(source_rendered.contains("\"acquisitions\""));
            assert!(source_rendered.contains("\"kind\":\"git_refusal\""));
            assert!(listing_rendered.contains("\"kind\":\"listing_refusal\""));
            assert!(listing_rendered.contains("\"written_bytes\":8"));
        }

        pub(in crate::evidence) fn exercise_planless_failure_variants() {
            static CONTRACT: Once = Once::new();
            CONTRACT.call_once(|| {
                v7_renders_one_open_post_child_refusal_as_exact_jsonl();
                v8_renders_every_causal_completed_child_without_singular_root_fields();
                v8_renders_one_completed_git_refusal();
                v7_renders_legacy_git_source_and_listing_refusals();
                v8_renders_every_call_of_one_present_source_acquisition();
                git_cancellation_state_and_stage_domains_are_exact();
                renders_one_exact_started_listing_interruption();
                every_closed_failure_state_has_exact_stage_cause_and_termination();
            });
        }

        #[test]
        fn v8_renders_every_call_of_one_present_source_acquisition() {
            let artifact = |output: &str| {
                ArtifactRequestPresentation::for_test(
                    child_request(),
                    AbsolutePath::parse(output).expect("the output fixture must parse"),
                    NonZeroU64::new(64).expect("the limit is non-zero"),
                )
            };
            let listing = GitCallPresentation::new(
                GitInvocationPresentation::Repository {
                    arguments: vec!["ls-tree".to_owned(), "HEAD".to_owned()],
                },
                artifact("/owned/listing"),
                child_result(),
                4,
            );
            let blob = GitCallPresentation::new(
                GitInvocationPresentation::Repository {
                    arguments: vec!["cat-file".to_owned(), "blob".to_owned()],
                },
                artifact("/owned/blob"),
                child_result(),
                8,
            );
            let acquisition = GitSourceAcquisitionPresentation::new(
                "src/lib.rs".to_owned(),
                SourceAcquisitionPresentation::Present,
                listing,
                vec![blob],
            );
            let failure = PlanlessFailure::causal_git_source_refusal(
                PlanlessGitStage::Discovery,
                GitProjectionPresentation::SourceRead,
                acquisition,
                Vec::new(),
                FailureClass::Repository,
                "source projection refused",
            );

            assert_eq!(
                field(&invocation(failure), "failure"),
                "{\"acquisitions\":[{\"calls\":[{\"child\":{\"completion\":{\"kind\":\
                 \"succeeded\"},\"stderr\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false},\"stdout\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false}},\"invocation\":{\"arguments\":[\"ls-tree\",\
                 \"HEAD\"],\"kind\":\"repository\"},\"request\":{\"child\":{\"arguments\":\
                 [\"--version\"],\"directory\":\"/repo\",\"environment\":[],\"program\":\
                 \"rustc\",\"stdout_capture\":\"structured\"},\"limit_bytes\":64,\"output\":\
                 \"/owned/listing\"},\"written_bytes\":4},{\"child\":{\"completion\":{\"kind\":\
                 \"succeeded\"},\"stderr\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false},\"stdout\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false}},\"invocation\":{\"arguments\":[\"cat-file\",\
                 \"blob\"],\"kind\":\"repository\"},\"request\":{\"child\":{\"arguments\":\
                 [\"--version\"],\"directory\":\"/repo\",\"environment\":[],\"program\":\
                 \"rustc\",\"stdout_capture\":\"structured\"},\"limit_bytes\":64,\"output\":\
                 \"/owned/blob\"},\"written_bytes\":8}],\"file\":\"src/lib.rs\",\"state\":\
                 \"present\"}],\"cause\":\"open\",\"class\":\"repository\",\"detail\":\
                 \"source projection refused\",\"kind\":\"git_refusal\",\"projection\":\
                 \"source_read\",\"stage\":\"git_discovery\"}"
            );
        }

        #[test]
        fn git_cancellation_state_and_stage_domains_are_exact() {
            let stages = PlanlessGitStage::every();
            assert_eq!(
                stages,
                [
                    PlanlessGitStage::Preflight,
                    PlanlessGitStage::Resolve,
                    PlanlessGitStage::Discovery,
                ]
            );
            let boundary = PlanlessFailure::git_boundary_before_start(
                PlanlessGitStage::Preflight,
                GitInvocationPresentation::Repository {
                    arguments: vec!["rev-parse".to_owned(), "--show-toplevel".to_owned()],
                },
                PlanlessCancellationCause::Interrupt,
                FailureClass::Tooling,
                "Git preflight interrupted",
            );
            let process_before = PlanlessFailure::git_process_before_start(
                PlanlessGitStage::Resolve,
                GitInvocationPresentation::Indexed {
                    index_file: PathBuf::from("/owned/index"),
                    arguments: vec!["write-tree".to_owned()],
                },
                PlanlessCancellationCause::FailFast,
                FailureClass::Tooling,
                "Git resolve cancelled",
                ArtifactRequestPresentation::for_test(
                    child_request(),
                    AbsolutePath::parse("/owned/git/stdout")
                        .expect("the output fixture must parse"),
                    NonZeroU64::new(64).expect("the limit is non-zero"),
                ),
                0,
            );
            let process_started = PlanlessFailure::git_process_started(
                PlanlessGitStage::Discovery,
                GitInvocationPresentation::Repository {
                    arguments: vec!["cat-file".to_owned(), "blob".to_owned()],
                },
                PlanlessCancellationCause::Poisoned,
                FailureClass::Tooling,
                "Git discovery cancelled",
                ArtifactRequestPresentation::for_test(
                    child_request(),
                    AbsolutePath::parse("/owned/git/stdout")
                        .expect("the output fixture must parse"),
                    NonZeroU64::new(64).expect("the limit is non-zero"),
                ),
                child_result(),
                3,
                3,
            );

            assert_eq!(
                field(&invocation(boundary), "failure"),
                "{\"cause\":\"interrupt\",\"class\":\"tooling\",\"detail\":\
                 \"Git preflight interrupted\",\"invocation\":{\"arguments\":[\
                 \"rev-parse\",\"--show-toplevel\"],\"kind\":\"repository\"},\
                 \"kind\":\"git_cancellation\",\"stage\":\"git_preflight\",\
                 \"state\":{\"kind\":\"boundary_before_start\"}}"
            );
            assert_eq!(
                field(&invocation(process_before), "failure"),
                "{\"cause\":\"fail_fast\",\"class\":\"tooling\",\"detail\":\
                 \"Git resolve cancelled\",\"invocation\":{\"arguments\":[\
                 \"write-tree\"],\"index_file\":\"/owned/index\",\"kind\":\
                 \"indexed\"},\"kind\":\"git_cancellation\",\"stage\":\
                 \"git_resolve\",\"state\":{\"aggregate_used_bytes\":0,\
                 \"kind\":\"process_before_start\",\"request\":{\"child\":{\
                 \"arguments\":[\"--version\"],\"directory\":\"/repo\",\
                 \"environment\":[],\"program\":\"rustc\",\"stdout_capture\":\
                 \"structured\"},\"limit_bytes\":64,\"output\":\
                 \"/owned/git/stdout\"}}}"
            );
            let started = field(&invocation(process_started), "failure");
            assert_eq!(
                started,
                "{\"cause\":\"poisoned\",\"class\":\"tooling\",\"detail\":\
                 \"Git discovery cancelled\",\"invocation\":{\"arguments\":[\
                 \"cat-file\",\"blob\"],\"kind\":\"repository\"},\"kind\":\
                 \"git_cancellation\",\"stage\":\"git_discovery\",\"state\":{\
                 \"aggregate_used_bytes\":3,\"child\":{\"completion\":{\"kind\":\
                 \"succeeded\"},\"stderr\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false},\"stdout\":{\"retained\":\"\",\"total_bytes\":\
                 0,\"truncated\":false}},\"kind\":\"process_started_and_reaped\",\
                 \"request\":{\"child\":{\"arguments\":[\"--version\"],\"directory\":\
                 \"/repo\",\"environment\":[],\"program\":\"rustc\",\
                 \"stdout_capture\":\"structured\"},\"limit_bytes\":64,\"output\":\
                 \"/owned/git/stdout\"},\"written_bytes\":3}}"
            );
            for forbidden in [
                "root_token",
                "descriptor",
                "reader",
                "executor",
                "budget_authority",
            ] {
                assert!(!started.contains(forbidden));
            }
        }

        #[test]
        fn git_stages_project_to_the_ordinary_pre_plan_domain() {
            assert_eq!(
                PlanlessGitStage::every().map(PlanlessGitStage::planless),
                [
                    PlanlessStage::Preflight,
                    PlanlessStage::Resolve,
                    PlanlessStage::Discovery,
                ]
            );
        }

        #[test]
        fn renders_one_exact_started_listing_interruption() {
            let request = ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec!["mutants".to_owned(), "--list".to_owned()],
                directory: PathBuf::from("/repo"),
                environment: vec![("RUSTUP_TOOLCHAIN".to_owned(), "1.97.0".to_owned())],
                stdout_capture: StdoutCapture::Diagnostic,
            };
            let child = ChildResult {
                completion: Completion::Failed {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(9).expect("nine is non-zero"),
                    },
                },
                observation: Observation::captured(
                    Capture::new("abc", 3).expect("the stdout fixture must build"),
                    Capture::new("warn", 8).expect("the stderr fixture must build"),
                ),
            };
            let failure = PlanlessFailure::listing_started_for_test(
                ListingKindPresentation::Target { index: 2 },
                ArtifactRequestPresentation::for_test(
                    request,
                    AbsolutePath::parse("/owned/mutation/listings/target-2.json")
                        .expect("the output fixture must parse"),
                    NonZeroU64::new(16 * 1024 * 1024).expect("the limit is non-zero"),
                ),
                PlanlessCancellationCause::Interrupt,
                FailureClass::Tooling,
                "listing cancelled after interruption",
                child,
                3,
                7,
            );
            let evidence = InvocationFailure::for_test(
                "HEAD",
                Mode::Mutation,
                JobLimit::new(NonZeroUsize::new(4).expect("four is non-zero"))
                    .expect("four jobs must be valid"),
                false,
                true,
                failure,
                vec![
                    AbsolutePath::parse("/tmp/z").expect("the retained path must parse"),
                    AbsolutePath::parse("/tmp/a").expect("the retained path must parse"),
                    AbsolutePath::parse("/tmp/z").expect("the retained path must parse"),
                ],
            );

            let rendered = evidence.render().expect("the evidence must compose");

            assert_eq!(
                rendered,
                "{\"event\":\"invocation_failure\",\"fail_fast\":false,\
                 \"failure\":{\"aggregate_used_bytes\":7,\"cause\":\"interrupt\",\
                 \"class\":\"tooling\",\"detail\":\"listing cancelled after interruption\",\
                 \"kind\":\"listing_cancellation\",\"listing\":{\"kind\":\"target\",\
                 \"target_index\":2},\"request\":{\"child\":{\"arguments\":[\"mutants\",\
                 \"--list\"],\"directory\":\"/repo\",\"environment\":[{\"name\":\
                 \"RUSTUP_TOOLCHAIN\",\"value\":\"1.97.0\"}],\"program\":\"cargo\",\
                 \"stdout_capture\":\"diagnostic\"},\"limit_bytes\":16777216,\
                 \"output\":\"/owned/mutation/listings/target-2.json\"},\"stage\":\
                 \"mutation_listing\",\"state\":{\"child\":{\"completion\":{\"exit\":\
                 \"exit code 9\",\"kind\":\"failed\"},\"stderr\":{\"retained\":\"warn\",\
                 \"total_bytes\":8,\"truncated\":true},\"stdout\":{\"retained\":\"abc\",\
                 \"total_bytes\":3,\"truncated\":false}},\"kind\":\"started_and_reaped\",\
                 \"written_bytes\":3}},\"jobs\":4,\"mode\":\"mutation\",\"phase\":\
                 \"pre_plan\",\"retained_artifacts\":[\"/tmp/a\",\"/tmp/z\"],\
                 \"schema_version\":13,\"selection\":{\"kind\":\"change\",\
                 \"queries\":[],\"selector\":\"HEAD\"},\"termination\":\
                 \"interrupted\",\"verbose\":true}\n"
            );
            for forbidden in [
                "\"run_id\":",
                "\"snapshot\":",
                "\"tools\":",
                "\"plan\":",
                "\"tasks\":",
                "\"outcomes\":",
                "\"verdict\":",
                "\"root_token\":",
                "\"descriptor\":",
                "\"reader\":",
                "\"budget\":",
            ] {
                assert!(!rendered.contains(forbidden));
            }
        }

        #[test]
        fn preserves_changed_and_missing_raw_target_requests_before_planning() {
            let failure = || {
                PlanlessFailure::refusal(
                    PlanlessStage::Selector,
                    FailureClass::Selector,
                    "selection refused",
                )
            };
            let jobs = JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid");
            let query = "pipeline::run".to_owned();
            let changed = InvocationFailure::new_selection(
                Some("HEAD"),
                &[query],
                false,
                Mode::Coverage,
                jobs,
                false,
                false,
                failure(),
                Vec::new(),
            )
            .render()
            .expect("the changed-function request must render");
            let missing = InvocationFailure::new_selection(
                None,
                &[],
                false,
                Mode::Test,
                jobs,
                false,
                false,
                failure(),
                Vec::new(),
            )
            .render()
            .expect("the missing raw request must render truthfully");

            assert!(changed.contains(
                "\"selection\":{\"kind\":\"changed-functions\",\"queries\":[\"pipeline::run\"],\"selector\":\"HEAD\"}"
            ));
            assert!(missing.contains("\"selection\":{\"kind\":\"missing\",\"queries\":[]}"));
        }

        #[test]
        fn preserves_an_all_functions_request_before_planning_without_fabricated_queries() {
            let evidence = InvocationFailure::new_selection(
                None,
                &[],
                true,
                Mode::Test,
                JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                true,
                false,
                PlanlessFailure::refusal(
                    PlanlessStage::Discovery,
                    FailureClass::Contract,
                    "inventory refused",
                ),
                Vec::new(),
            )
            .render()
            .expect("the exhaustive taskless request must render");

            let event: serde_json::Value =
                serde_json::from_str(&evidence).expect("the evidence must be valid JSON");
            let expected: serde_json::Value = serde_json::from_str(r#"{"kind":"all-functions"}"#)
                .expect("the static expected selection must be valid JSON");

            assert_eq!(event.pointer("/selection"), Some(&expected));
        }

        #[test]
        fn preserves_conflicting_all_functions_operands_before_planning() {
            let query = "pipeline::run".to_owned();
            let evidence = InvocationFailure::new_selection(
                Some("HEAD"),
                &[query],
                true,
                Mode::Test,
                JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                false,
                false,
                PlanlessFailure::refusal(
                    PlanlessStage::Selector,
                    FailureClass::Contract,
                    "selection refused",
                ),
                Vec::new(),
            )
            .render()
            .expect("the conflicting request must render truthfully");

            let event: serde_json::Value =
                serde_json::from_str(&evidence).expect("the evidence must be valid JSON");
            let expected: serde_json::Value = serde_json::from_str(
                r#"{"kind":"all-functions","queries":["pipeline::run"],"selector":"HEAD"}"#,
            )
            .expect("the static expected selection must be valid JSON");

            assert_eq!(event.pointer("/selection"), Some(&expected));
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one table pins the complete closed failure-state projection"
        )]
        fn every_closed_failure_state_has_exact_stage_cause_and_termination() {
            let artifact = |output: &str| {
                ArtifactRequestPresentation::for_test(
                    child_request(),
                    AbsolutePath::parse(output).expect("the output fixture must parse"),
                    NonZeroU64::new(16).expect("the limit is non-zero"),
                )
            };
            let cases = [
                (
                    PlanlessFailure::refusal_for_test(
                        PlanlessStage::Metadata,
                        FailureClass::Repository,
                        "metadata refused",
                    ),
                    "{\"cause\":\"open\",\"class\":\"repository\",\"detail\":\
                     \"metadata refused\",\"kind\":\"refusal\",\"stage\":\"metadata\"}",
                    "\"failed\"",
                ),
                (
                    PlanlessFailure::child_before_start_for_test(
                        PlanlessChildStage::Probe,
                        child_request(),
                        PlanlessCancellationCause::FailFast,
                        FailureClass::Tooling,
                        "probe cancelled",
                    ),
                    "{\"cause\":\"fail_fast\",\"class\":\"tooling\",\"detail\":\
                     \"probe cancelled\",\"kind\":\"child_cancellation\",\"request\":{\
                     \"arguments\":[\"--version\"],\"directory\":\"/repo\",\
                     \"environment\":[],\"program\":\"rustc\",\"stdout_capture\":\
                     \"structured\"},\"stage\":\"probe\",\"state\":{\"kind\":\
                     \"before_start\"}}",
                    "\"failed\"",
                ),
                (
                    PlanlessFailure::child_started_for_test(
                        PlanlessChildStage::Metadata,
                        child_request(),
                        PlanlessCancellationCause::Interrupt,
                        FailureClass::Tooling,
                        "metadata interrupted",
                        child_result(),
                    ),
                    "{\"cause\":\"interrupt\",\"class\":\"tooling\",\"detail\":\
                     \"metadata interrupted\",\"kind\":\"child_cancellation\",\
                     \"request\":{\"arguments\":[\"--version\"],\"directory\":\"/repo\",\
                     \"environment\":[],\"program\":\"rustc\",\"stdout_capture\":\
                     \"structured\"},\"stage\":\"metadata\",\"state\":{\"child\":{\
                     \"completion\":{\"kind\":\"succeeded\"},\"stderr\":{\"retained\":\
                     \"\",\"total_bytes\":0,\"truncated\":false},\"stdout\":{\
                     \"retained\":\"\",\"total_bytes\":0,\"truncated\":false}},\
                     \"kind\":\"started_and_reaped\"}}",
                    "\"interrupted\"",
                ),
                (
                    PlanlessFailure::listing_before_start_for_test(
                        ListingKindPresentation::Initial,
                        artifact("/owned/initial.json"),
                        PlanlessCancellationCause::Poisoned,
                        FailureClass::Internal,
                        "listing authority poisoned",
                        5,
                    ),
                    "{\"aggregate_used_bytes\":5,\"cause\":\"poisoned\",\"class\":\
                     \"internal\",\"detail\":\"listing authority poisoned\",\"kind\":\
                     \"listing_cancellation\",\"listing\":{\"kind\":\"initial\"},\
                     \"request\":{\"child\":{\"arguments\":[\"--version\"],\
                     \"directory\":\"/repo\",\"environment\":[],\"program\":\"rustc\",\
                     \"stdout_capture\":\"structured\"},\"limit_bytes\":16,\"output\":\
                     \"/owned/initial.json\"},\"stage\":\"mutation_listing\",\"state\":{\
                     \"kind\":\"before_start\"}}",
                    "\"failed\"",
                ),
                (
                    PlanlessFailure::listing_before_start_for_test(
                        ListingKindPresentation::Global,
                        artifact("/owned/global.json"),
                        PlanlessCancellationCause::FailFast,
                        FailureClass::Tooling,
                        "listing fail fast",
                        9,
                    ),
                    "{\"aggregate_used_bytes\":9,\"cause\":\"fail_fast\",\"class\":\
                     \"tooling\",\"detail\":\"listing fail fast\",\"kind\":\
                     \"listing_cancellation\",\"listing\":{\"kind\":\"global\"},\
                     \"request\":{\"child\":{\"arguments\":[\"--version\"],\
                     \"directory\":\"/repo\",\"environment\":[],\"program\":\"rustc\",\
                     \"stdout_capture\":\"structured\"},\"limit_bytes\":16,\"output\":\
                     \"/owned/global.json\"},\"stage\":\"mutation_listing\",\"state\":{\
                     \"kind\":\"before_start\"}}",
                    "\"failed\"",
                ),
            ];

            for (failure, expected_failure, expected_termination) in cases {
                let evidence = invocation(failure);
                assert_eq!(field(&evidence, "failure"), expected_failure);
                assert_eq!(field(&evidence, "termination"), expected_termination);
                assert_eq!(
                    evidence
                        .render()
                        .expect("the evidence must compose")
                        .lines()
                        .count(),
                    1
                );
            }
        }
    }

    /// The `PlanlessFailure` constructor contracts.
    mod planless_failure {
        mod child_before_start {
            use crate::evidence::tests::render::expected_prior_children;
            use crate::evidence::tests::render::{child_request, prior_children};
            use crate::evidence::{
                PlanlessCancellationCause, PlanlessChildStage, PlanlessFailure, planless_failure,
            };
            use crate::failure::FailureClass;

            #[test]
            fn retains_exact_cancellation_with_empty_or_ordered_prior_children() {
                for count in [0, 2] {
                    let expected_children =
                        serde_json::Value::Array(expected_prior_children(count));
                    let failure = PlanlessFailure::child_before_start(
                        PlanlessChildStage::Probe,
                        child_request(),
                        PlanlessCancellationCause::Interrupt,
                        FailureClass::Tooling,
                        "cancelled",
                        prior_children(count),
                    );

                    let value: serde_json::Value =
                        serde_json::from_str(&planless_failure(&failure).render())
                            .expect("cancellation JSON");

                    for (path, expected) in [
                        ("/kind", "child_cancellation"),
                        ("/cause", "interrupt"),
                        ("/state/kind", "before_start"),
                        ("/request/program", "rustc"),
                    ] {
                        assert_eq!(
                            value.pointer(path).and_then(serde_json::Value::as_str),
                            Some(expected)
                        );
                    }
                    assert_eq!(
                        value
                            .get("children")
                            .and_then(serde_json::Value::as_array)
                            .map(Vec::len),
                        (count > 0).then_some(count)
                    );
                    assert!(value.pointer("/state/child").is_none());
                    assert_eq!(
                        value.get("children"),
                        (count > 0).then_some(&expected_children)
                    );
                    if count == 0 {
                        assert!(value.get("children").is_none());
                    }
                }
            }
        }

        mod child_started {
            use crate::evidence::tests::render::expected_prior_children;
            use crate::evidence::tests::render::{
                child_request, child_with_stdout, prior_children,
            };
            use crate::evidence::{
                PlanlessCancellationCause, PlanlessChildStage, PlanlessFailure, planless_failure,
            };
            use crate::failure::FailureClass;

            #[test]
            fn retains_exact_cancellation_with_empty_or_ordered_prior_children() {
                for count in [0, 2] {
                    let expected_children =
                        serde_json::Value::Array(expected_prior_children(count));
                    let failure = PlanlessFailure::child_started(
                        PlanlessChildStage::Probe,
                        child_request(),
                        PlanlessCancellationCause::Interrupt,
                        FailureClass::Tooling,
                        "cancelled",
                        child_with_stdout("partial"),
                        prior_children(count),
                    );

                    let value: serde_json::Value =
                        serde_json::from_str(&planless_failure(&failure).render())
                            .expect("cancellation JSON");

                    for (path, expected) in [
                        ("/kind", "child_cancellation"),
                        ("/cause", "interrupt"),
                        ("/state/kind", "started_and_reaped"),
                        ("/request/program", "rustc"),
                    ] {
                        assert_eq!(
                            value.pointer(path).and_then(serde_json::Value::as_str),
                            Some(expected)
                        );
                    }
                    assert_eq!(
                        value
                            .get("children")
                            .and_then(serde_json::Value::as_array)
                            .map(Vec::len),
                        (count > 0).then_some(count)
                    );
                    assert_eq!(
                        value
                            .pointer("/state/child/stdout/retained")
                            .and_then(serde_json::Value::as_str),
                        Some("partial")
                    );
                    assert_eq!(
                        value
                            .pointer("/state/child/completion/exit")
                            .and_then(serde_json::Value::as_str),
                        Some("exit code 9")
                    );
                    assert_eq!(
                        value.get("children"),
                        (count > 0).then_some(&expected_children)
                    );
                    if count == 0 {
                        assert!(value.get("children").is_none());
                    }
                }
            }
        }

        mod child_refusal {
            use super::super::super::planless_failure;
            use crate::evidence::{PlanlessChildStage, PlanlessFailure};
            use crate::failure::FailureClass;
            use crate::model::task::Observation;
            use crate::process::{ChildRequest, ChildResult, Completion, StdoutCapture};
            use std::path::PathBuf;

            #[test]
            fn retains_the_completed_child_and_its_exact_request() {
                let request = ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["nextest".to_owned(), "list".to_owned()],
                    directory: PathBuf::from("/repo"),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Structured,
                };
                let child = ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                };

                let failure = PlanlessFailure::child_refusal(
                    PlanlessChildStage::Probe,
                    request,
                    FailureClass::Contract,
                    "inventory mapping refused",
                    child,
                );

                assert_eq!(
                    planless_failure(&failure).render(),
                    "{\"cause\":\"open\",\"child\":{\"completion\":{\"kind\":\
                 \"succeeded\"},\"stderr\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false},\"stdout\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false}},\"class\":\"contract\",\"detail\":\
                 \"inventory mapping refused\",\"kind\":\"child_refusal\",\"request\":{\
                 \"arguments\":[\"nextest\",\"list\"],\"directory\":\"/repo\",\
                 \"environment\":[],\"program\":\"cargo\",\"stdout_capture\":\
                 \"structured\"},\"stage\":\"probe\"}"
                );
            }
        }

        use super::super::planless_failure;
        use crate::evidence::{PlanlessFailure, PlanlessStage};
        use crate::failure::FailureClass;

        #[test]
        fn renders_one_ordinary_refusal() {
            let failure = PlanlessFailure::refusal(
                PlanlessStage::Planning,
                FailureClass::Contract,
                "plan refused",
            );

            let rendered = planless_failure(&failure).render();

            assert_eq!(
                rendered,
                "{\"cause\":\"open\",\"class\":\"contract\",\"detail\":\
                 \"plan refused\",\"kind\":\"refusal\",\"stage\":\"planning\"}"
            );
        }
    }

    /// The `planless_child_refusal` contract.
    mod planless_child_refusal {
        use super::super::planless_child_refusal;
        use crate::evidence::PlanlessChildStage;
        use crate::evidence::json::{Object, Value};
        use crate::failure::FailureClass;
        use crate::model::task::{Diagnostic, Observation};
        use crate::process::{ChildRequest, ChildResult, Completion, StdoutCapture};
        use std::path::PathBuf;

        #[test]
        fn renders_the_open_post_child_shape() {
            let request = ChildRequest {
                program: "rustc".to_owned(),
                arguments: vec!["--version".to_owned()],
                directory: PathBuf::from("/repo"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Structured,
            };
            let child = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            };
            let detail = Diagnostic::bounded("probe projection refused");

            let entries = planless_child_refusal(
                PlanlessChildStage::Probe,
                &request,
                FailureClass::Tooling,
                &detail,
                &child,
            );

            assert_eq!(
                Value::Object(Object::from_known(entries)).render(),
                "{\"cause\":\"open\",\"child\":{\"completion\":{\"kind\":\
                 \"succeeded\"},\"stderr\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false},\"stdout\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false}},\"class\":\"tooling\",\"detail\":\
                 \"probe projection refused\",\"kind\":\"child_refusal\",\"request\":{\
                 \"arguments\":[\"--version\"],\"directory\":\"/repo\",\
                 \"environment\":[],\"program\":\"rustc\",\"stdout_capture\":\
                 \"structured\"},\"stage\":\"probe\"}"
            );
        }
    }

    /// The `planless_git_failure` contract.
    mod planless_git_failure {
        use super::super::{PlanlessGitState, planless_git_failure};
        use crate::evidence::json::{Object, Value};
        use crate::evidence::{
            GitInvocationPresentation, PlanlessCancellationCause, PlanlessGitStage,
        };
        use crate::failure::FailureClass;
        use crate::model::task::Diagnostic;

        #[test]
        fn renders_one_boundary_before_start_cancellation() {
            let invocation = GitInvocationPresentation::Repository {
                arguments: vec!["rev-parse".to_owned(), "--show-toplevel".to_owned()],
            };
            let detail = Diagnostic::bounded("Git preflight interrupted");

            let entries = planless_git_failure(
                PlanlessGitStage::Preflight,
                &invocation,
                PlanlessCancellationCause::Interrupt,
                FailureClass::Tooling,
                &detail,
                &PlanlessGitState::BoundaryBeforeStart,
            );

            assert_eq!(
                Value::Object(Object::from_known(entries)).render(),
                "{\"cause\":\"interrupt\",\"class\":\"tooling\",\"detail\":\
                 \"Git preflight interrupted\",\"invocation\":{\"arguments\":[\
                 \"rev-parse\",\"--show-toplevel\"],\"kind\":\"repository\"},\
                 \"kind\":\"git_cancellation\",\"stage\":\"git_preflight\",\
                 \"state\":{\"kind\":\"boundary_before_start\"}}"
            );
        }
    }

    /// The `RunId::of` contract.
    mod run_id_of {
        use super::super::tools;
        use super::{
            ToolProbe, options, run, snapshot, snapshot_with_cargo_inputs, snapshot_with_roots,
            snapshot_with_tools,
        };
        use crate::cli::Mode;
        use crate::evidence::{RunId, RunOptions, SchemaVersion};
        use crate::model::digest::Digest;
        use crate::model::repository::{
            AbsolutePath, CargoExecutionInputs, ConfigurationGraphFingerprint,
            InheritedEnvironmentFingerprint, RepositorySnapshot, SourceLockFingerprint, ToolName,
            ToolVersions, Version, fixture_cargo_execution_inputs,
        };
        use crate::model::selector::Selector;
        use std::collections::BTreeSet;

        /// The identity of one invocation's inputs.
        fn identity(selector: &str, head: char, mode: Mode) -> RunId {
            let parsed = Selector::parse(selector).expect("the fixture selector must parse");
            RunId::of(&snapshot(head), parsed.kind(), mode, options())
        }

        /// One snapshot carrying an exact compiler report.
        fn exact_snapshot(build: Option<&str>) -> RepositorySnapshot {
            let suffix = build.map_or_else(String::new, |value| format!(" {value}"));
            let probe = ToolProbe::parse(ToolName::Rustc, &format!("rustc 1.97.0{suffix}"))
                .expect("the exact fixture probe must parse");
            let tools =
                ToolVersions::from_probes(vec![probe]).expect("the exact fixture pins must build");
            snapshot_with_tools('a', tools)
        }

        /// The identity of one invocation carrying an exact compiler report.
        fn exact_identity(build: Option<&str>) -> RunId {
            let recorded = exact_snapshot(build);
            let selector = Selector::parse("HEAD").expect("the fixture selector must parse");
            RunId::of(&recorded, selector.kind(), Mode::Test, options())
        }

        #[test]
        fn identical_invocations_share_one_identity() {
            assert_eq!(
                identity("main..", 'a', Mode::Test),
                identity("main..", 'a', Mode::Test)
            );
        }

        #[test]
        fn equivalent_selector_spellings_share_one_identity() {
            assert_eq!(
                identity("main..", 'a', Mode::Test),
                identity("main..HEAD", 'a', Mode::Test)
            );
        }

        #[test]
        fn a_different_head_gives_a_different_identity() {
            assert_ne!(
                identity("main..", 'a', Mode::Test),
                identity("main..", 'b', Mode::Test)
            );
        }

        #[test]
        fn a_different_mode_gives_a_different_identity() {
            assert_ne!(
                identity("main..", 'a', Mode::Test),
                identity("main..", 'a', Mode::Coverage)
            );
        }

        #[test]
        fn an_excluded_root_changes_the_identity() {
            let parsed = Selector::parse("HEAD").expect("the fixture selector must parse");
            let excluded = BTreeSet::from([AbsolutePath::parse("/tmp/rust-test-isolator")
                .expect("the fixture output root must parse")]);
            assert_ne!(
                RunId::of(&snapshot('a'), parsed.kind(), Mode::Test, options()),
                RunId::of(
                    &snapshot_with_roots('a', excluded),
                    parsed.kind(),
                    Mode::Test,
                    options()
                )
            );
        }

        #[test]
        fn each_cargo_execution_input_changes_only_the_v5_identity() {
            let fixture = fixture_cargo_execution_inputs();
            let changed_configuration = CargoExecutionInputs::new(
                ConfigurationGraphFingerprint::new(Digest::of_bytes(b"changed-configuration")),
                fixture.source_lock(),
                fixture.inherited_environment(),
            );
            let changed_lock = CargoExecutionInputs::new(
                fixture.configuration_graph(),
                SourceLockFingerprint::new(Digest::of_bytes(b"changed-lock")),
                fixture.inherited_environment(),
            );
            let changed_environment = CargoExecutionInputs::new(
                fixture.configuration_graph(),
                fixture.source_lock(),
                InheritedEnvironmentFingerprint::new(Digest::of_bytes(b"changed-environment")),
            );
            let tools = ToolVersions::new(vec![(
                ToolName::Rustc,
                Version::parse("1.97.0").expect("the fixture version must parse"),
            )])
            .expect("the fixture pins must build");
            let selector = Selector::parse("HEAD").expect("the selector must parse");
            let baseline = snapshot_with_cargo_inputs('a', fixture, BTreeSet::new(), tools.clone());
            let variants = [
                snapshot_with_cargo_inputs(
                    'a',
                    changed_configuration,
                    BTreeSet::new(),
                    tools.clone(),
                ),
                snapshot_with_cargo_inputs('a', changed_lock, BTreeSet::new(), tools.clone()),
                snapshot_with_cargo_inputs('a', changed_environment, BTreeSet::new(), tools),
            ];
            let current = RunId::of(&baseline, selector.kind(), Mode::Test, options());
            let legacy = RunId::of_schema(
                &baseline,
                selector.kind(),
                Mode::Test,
                options(),
                SchemaVersion::V4,
            );

            for variant in variants {
                assert_ne!(
                    RunId::of(&variant, selector.kind(), Mode::Test, options()),
                    current
                );
                assert_eq!(
                    RunId::of_schema(
                        &variant,
                        selector.kind(),
                        Mode::Test,
                        options(),
                        SchemaVersion::V4,
                    ),
                    legacy
                );
            }
        }

        #[test]
        fn fail_fast_changes_the_identity() {
            let parsed = Selector::parse("HEAD").expect("the fixture selector must parse");
            let regular = options();
            let fail_fast = RunOptions {
                fail_fast: true,
                ..regular
            };
            assert_ne!(
                RunId::of(&snapshot('a'), parsed.kind(), Mode::Test, regular),
                RunId::of(&snapshot('a'), parsed.kind(), Mode::Test, fail_fast)
            );
        }

        #[test]
        fn a_different_range_start_gives_a_different_identity() {
            assert_ne!(
                identity("main..", 'a', Mode::Test),
                identity("topic..", 'a', Mode::Test)
            );
        }

        #[test]
        fn the_shorthand_and_a_range_give_different_identities() {
            assert_ne!(
                identity("HEAD", 'a', Mode::Test),
                identity("main..", 'a', Mode::Test)
            );
        }

        #[test]
        fn renders_as_thirty_two_hexadecimal_digits() {
            let identity = identity("HEAD", 'a', Mode::Test);
            let rendered = identity.to_string();
            assert_eq!(rendered.len(), 32);
            assert!(rendered.chars().all(|digit| digit.is_ascii_hexdigit()));
            assert_eq!(format!("{:032x}", identity.digest().get()), rendered);
        }

        #[test]
        fn a_run_carries_the_identity_of_its_own_inputs() {
            let composed = run("main..", 'a', &[]);
            assert_eq!(composed.run_id(), identity("main..", 'a', Mode::Test));
        }

        #[test]
        fn exact_probe_metadata_is_part_of_the_identity_and_evidence() {
            let first = exact_identity(Some("(alpha 2026-08-01)"));
            let second = exact_identity(Some("(beta 2026-08-01)"));
            let no_build = exact_identity(None);
            let first_tools = tools(&exact_snapshot(Some("(alpha 2026-08-01)")));
            let second_tools = tools(&exact_snapshot(Some("(beta 2026-08-01)")));
            let no_build_tools = tools(&exact_snapshot(None));
            let declared_tools = tools(&snapshot('a'));

            assert_ne!(first, second);
            assert_ne!(first_tools, second_tools);
            assert_ne!(first, no_build);
            assert_ne!(no_build, identity("HEAD", 'a', Mode::Test));
            assert_ne!(no_build_tools, declared_tools);
            assert!(no_build_tools.render().contains("\"exact\":true"));
        }
    }

    /// The `Run::summary_event` contract.
    mod summary_event {
        use super::super::coverage_claim;
        use super::run;
        use crate::evidence::json::{Key, Value};

        #[test]
        fn renders_the_terminal_identity_and_empty_verdict() {
            let run = run("HEAD", 'a', &[]);
            let outcomes = run
                .wire_outcomes()
                .expect("the empty run has an injective task order");

            let event = run
                .summary_event(&outcomes, &mut coverage_claim)
                .expect("the summary fixture must compose");
            let observed = ["event", "verdict", "task_count", "termination"].map(|name| {
                event
                    .object()
                    .get(&Key::parse(name).expect("the fixture key must parse"))
                    .map(Value::render)
                    .expect("the summary field must exist")
            });

            assert_eq!(
                observed,
                [
                    "\"run_summary\"",
                    "\"empty_selection\"",
                    "0",
                    "\"completed\"",
                ]
            );
        }
    }

    /// The `task_failure` contract.
    mod task_failure {
        use super::super::task_failure;
        use super::{inherent_owner, snapshot, task, task_with_owner, trait_owner};
        use crate::evidence::SchemaVersion;
        use crate::model::function::{Owner, TraitPath, TypePath};
        use crate::model::task::{Observation, TaskFailure};

        #[test]
        fn v7_retains_the_exact_failure_and_structured_target_identity() {
            let failure = TaskFailure::ZeroTestsSelected;
            let observation = Observation::blank();
            let task = task("double");
            let snapshot = snapshot('a');

            let rendered =
                task_failure(SchemaVersion::V7, &failure, &observation, &task, &snapshot).render();
            let value: serde_json::Value =
                serde_json::from_str(&rendered).expect("the failure object must parse");
            let observed = [
                "/kind",
                "/checked",
                "/found",
                "/target_detail/package",
                "/target_detail/name",
                "/target_detail/owner/kind",
                "/contracts/0/class",
                "/contracts/1/class",
            ]
            .map(|pointer| value.pointer(pointer).and_then(serde_json::Value::as_str));

            assert_eq!(
                observed,
                [
                    Some("zero-tests-selected"),
                    Some("the exact task selection contained at least one runnable test"),
                    Some("zero selected tests"),
                    Some("rust-test-isolator"),
                    Some("double"),
                    Some("free"),
                    Some("unit"),
                    Some("property"),
                ]
            );
        }

        #[test]
        fn v7_distinguishes_same_named_inherent_and_trait_methods() {
            let failure = TaskFailure::ZeroTestsSelected;
            let observation = Observation::blank();
            let tasks = [
                task_with_owner("execute", inherent_owner()),
                task_with_owner("execute", trait_owner()),
            ];
            let snapshot = snapshot('a');

            let observed = tasks.map(|task| {
                let rendered =
                    task_failure(SchemaVersion::V7, &failure, &observation, &task, &snapshot)
                        .render();
                let value: serde_json::Value =
                    serde_json::from_str(&rendered).expect("the failure object must parse");
                let identity = value
                    .pointer("/target_detail")
                    .expect("the V7 failure must carry target identity");
                [
                    identity
                        .pointer("/name")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    identity
                        .pointer("/owner/kind")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    identity
                        .pointer("/owner/type_path")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    identity
                        .pointer("/owner/trait_path")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                ]
            });
            let expected = [
                [
                    Some("execute".to_owned()),
                    Some("inherent".to_owned()),
                    Some("Worker".to_owned()),
                    None,
                ],
                [
                    Some("execute".to_owned()),
                    Some("trait".to_owned()),
                    Some("Worker".to_owned()),
                    Some("Execute".to_owned()),
                ],
            ];

            assert_eq!(
                observed, expected,
                "V7 failed-task identity must retain the canonical method owner"
            );
        }

        #[test]
        fn v11_adds_generic_trait_identity_without_changing_v10() {
            let failure = TaskFailure::ZeroTestsSelected;
            let observation = Observation::blank();
            let task = task_with_owner(
                "from",
                Owner::Trait {
                    trait_path: TraitPath::parse("From<process::Error>")
                        .expect("the generic trait path must parse"),
                    type_path: TypePath::parse("Error").expect("the type path must parse"),
                },
            );
            let snapshot = snapshot('a');

            let observed = [SchemaVersion::V10, SchemaVersion::V11].map(|version| {
                let rendered =
                    task_failure(version, &failure, &observation, &task, &snapshot).render();
                let value: serde_json::Value =
                    serde_json::from_str(&rendered).expect("the failure object must parse");
                value
                    .pointer("/target_detail/owner/trait_path")
                    .and_then(serde_json::Value::as_str)
                    .expect("the trait owner path must exist")
                    .to_owned()
            });

            assert_eq!(
                observed,
                ["From".to_owned(), "From<process::Error>".to_owned()]
            );
        }
    }

    /// The `task_refusal` contract.
    mod task_refusal {
        use super::super::task_refusal;
        use super::{inherent_owner, snapshot, task, task_with_owner, trait_owner};
        use crate::evidence::SchemaVersion;
        use crate::failure::FailureClass;
        use crate::model::task::Diagnostic;

        #[test]
        fn v7_retains_the_exact_refusal_and_structured_target_identity() {
            let detail = Diagnostic::bounded("runner setup refused");
            let task = task("double");
            let snapshot = snapshot('a');

            let rendered = task_refusal(
                SchemaVersion::V7,
                FailureClass::Tooling,
                &detail,
                &task,
                &snapshot,
            )
            .render();
            let value: serde_json::Value =
                serde_json::from_str(&rendered).expect("the refusal object must parse");
            let observed = [
                "/kind",
                "/detail",
                "/command/state",
                "/target_detail/package",
                "/target_detail/name",
                "/target_detail/owner/kind",
                "/contracts/0/class",
                "/contracts/1/class",
            ]
            .map(|pointer| value.pointer(pointer).and_then(serde_json::Value::as_str));

            assert_eq!(
                observed,
                [
                    Some("runner-failure"),
                    Some("runner setup refused"),
                    Some("not-observed"),
                    Some("rust-test-isolator"),
                    Some("double"),
                    Some("free"),
                    Some("unit"),
                    Some("property"),
                ]
            );
        }

        #[test]
        fn v7_distinguishes_same_named_inherent_and_trait_methods() {
            let detail = Diagnostic::bounded("runner setup refused");
            let tasks = [
                task_with_owner("execute", inherent_owner()),
                task_with_owner("execute", trait_owner()),
            ];
            let snapshot = snapshot('a');

            let observed = tasks.map(|task| {
                let rendered = task_refusal(
                    SchemaVersion::V7,
                    FailureClass::Tooling,
                    &detail,
                    &task,
                    &snapshot,
                )
                .render();
                let value: serde_json::Value =
                    serde_json::from_str(&rendered).expect("the refusal object must parse");
                let identity = value
                    .pointer("/target_detail")
                    .expect("the V7 refusal must carry target identity");
                [
                    identity
                        .pointer("/name")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    identity
                        .pointer("/owner/kind")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    identity
                        .pointer("/owner/type_path")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    identity
                        .pointer("/owner/trait_path")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                ]
            });
            let expected = [
                [
                    Some("execute".to_owned()),
                    Some("inherent".to_owned()),
                    Some("Worker".to_owned()),
                    None,
                ],
                [
                    Some("execute".to_owned()),
                    Some("trait".to_owned()),
                    Some("Worker".to_owned()),
                    Some("Execute".to_owned()),
                ],
            ];

            assert_eq!(
                observed, expected,
                "V7 refused-task identity must retain the canonical method owner"
            );
        }
    }

    /// The closed `TaskFailure` evidence projection.
    mod failure_evidence {
        use super::super::{coverage_dimension, failed};
        use crate::failure::FailureClass;
        use crate::model::task::{CoverageDimension, Diagnostic, FailedExit, TaskFailure};
        use core::num::{NonZeroU8, NonZeroU32};

        /// Renders one failure object.
        fn rendered(failure: &TaskFailure) -> String {
            failed(failure).render()
        }

        #[test]
        fn renders_a_child_exit() {
            assert_eq!(
                rendered(&TaskFailure::ChildExit {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(101).expect("one hundred and one is positive"),
                    },
                }),
                "{\"class\":\"verification\",\"exit\":\"exit code 101\",\"kind\":\"child-exit\"}"
            );
        }

        #[test]
        fn renders_a_counted_test_failure() {
            let count = NonZeroU32::new(2).expect("two is positive");
            let failure = TaskFailure::SkippedRequiredTests { count };

            assert!(rendered(&failure).contains("\"count\":2"));
        }

        #[test]
        fn renders_a_runner_failure() {
            let failure = TaskFailure::RunnerFailure {
                class: FailureClass::Tooling,
                detail: Diagnostic::bounded("cargo-nextest could not start"),
            };
            assert_eq!(
                rendered(&failure),
                "{\"class\":\"tooling\",\"detail\":\"cargo-nextest could not start\",\"kind\":\"runner-failure\"}"
            );
        }

        #[test]
        fn renders_a_zero_test_selection() {
            assert_eq!(
                rendered(&TaskFailure::ZeroTestsSelected),
                "{\"class\":\"verification\",\"kind\":\"zero-tests-selected\"}"
            );
        }

        #[test]
        fn renders_each_plain_coverage_dimension() {
            assert_eq!(
                [CoverageDimension::Line, CoverageDimension::Region]
                    .map(|dimension| coverage_dimension(dimension).render()),
                ["{\"kind\":\"line\"}", "{\"kind\":\"region\"}"]
            );
        }
    }

    /// The `Run` contracts.
    pub(super) mod run {
        use crate::evidence::Run;

        /// Runs retaining the supplied owner in each selection shape or a task outcome.
        pub(in crate::evidence) fn selection_owner_runs(argument: &str) -> Vec<Run> {
            use super::super::tests::{generic_trait_task, options, snapshot};
            use crate::cli::Mode;
            use crate::discover::current::{ExcludedFunction, FunctionDisposition};
            use crate::discover::spans::IndexedFunction;
            use crate::evidence::{RunSelection, SelectionFunction};
            use crate::model::function::{
                CfgActivity, ExplicitInputs, PredicateEvidence, Visibility,
            };
            use crate::model::selector::Selector;
            use crate::model::task::{Observation, RunSummary, TaskOutcome, TerminalState};
            let target = generic_trait_task(argument).target().clone();
            let predicate =
                PredicateEvidence::new("#[cfg(windows)]").expect("predicate must build");
            let inactive = IndexedFunction::for_test(
                target.id().clone(),
                Visibility::PrivateImplementation,
                CfgActivity::Inactive {
                    predicate: predicate.clone(),
                },
                0..32,
                1,
                ExplicitInputs::Present,
            );
            let function = SelectionFunction {
                query: format!("model::<From<{argument}> for Error>::from"),
                target: target.clone(),
                disposition: FunctionDisposition::Selected,
            };
            let mut runs: Vec<_> = [
                RunSelection::AllFunctions {
                    selected: vec![target],
                    excluded: Vec::new(),
                },
                RunSelection::AllFunctions {
                    selected: Vec::new(),
                    excluded: vec![ExcludedFunction::for_test(inactive, predicate)],
                },
                RunSelection::Functions {
                    functions: vec![function.clone()],
                },
                RunSelection::ChangedFunctions {
                    selector: Selector::parse("HEAD").expect("selector must parse"),
                    functions: vec![SelectionFunction {
                        disposition: FunctionDisposition::OutsideChange,
                        ..function
                    }],
                },
            ]
            .into_iter()
            .map(|selection| {
                Run::selected(
                    selection,
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), Mode::Test, Vec::new())
                        .expect("empty summary must build"),
                )
            })
            .collect();
            runs.push(Run::new(
                Selector::parse("HEAD").expect("selector must parse"),
                options(),
                RunSummary::from_outcomes(
                    snapshot('a'),
                    Mode::Test,
                    vec![TaskOutcome {
                        task: generic_trait_task(argument),
                        state: TerminalState::Passed {
                            observation: Observation::blank(),
                        },
                    }],
                )
                .expect("task outcome must build"),
            ));
            runs
        }

        mod selected {
            use super::super::selection_evidence::run;
            use super::selection_owner_runs;
            use crate::cli::Mode;
            use crate::evidence::{RunId, RunOptions, RunSelection, SchemaVersion};
            use crate::model::selector::Selector;

            #[test]
            fn selector_only_run_id_matches_the_public_change_identity() {
                let selector = Selector::parse("HEAD").expect("the selector must parse");
                let expected = RunId::of(
                    &super::super::snapshot('a'),
                    selector.kind(),
                    Mode::Test,
                    RunOptions {
                        jobs: super::super::options().jobs,
                        fail_fast: super::super::options().fail_fast,
                    },
                );

                assert_eq!(run(RunSelection::change(selector)).run_id(), expected);
            }

            #[test]
            fn extended_owners_choose_v15_in_every_selection_shape() {
                for argument in ["&str", "&'a Input", "'static", "Wrapper<&mut Input>"] {
                    for evidence in selection_owner_runs(argument) {
                        assert_eq!(evidence.schema_version(), SchemaVersion::V15);
                    }
                }
                for evidence in selection_owner_runs("Input") {
                    assert_eq!(evidence.schema_version(), SchemaVersion::CURRENT);
                }
            }
        }

        /// The `Run::events` contract.
        pub(in crate::evidence) mod events {
            use super::super::super::{coverage_claim, failed};
            use super::super::{
                ToolProbe, contracts, key, options, run, snapshot, snapshot_with_tools, target,
                task,
            };
            use crate::cli::Mode;
            use crate::evidence::json::{Key, Value};
            use crate::evidence::{Error, Event, Run, RunTermination, SchemaVersion};
            use crate::failure::FailureClass;
            use crate::model::contract::{Property, TestClass, Unit};
            use crate::model::digest::Digest;
            use crate::model::function::{Identifier, PackageName};
            use crate::model::mutation::MutationCandidate;
            use crate::model::repository::{
                AbsolutePath, RepositoryPath, RepositorySnapshot, ToolName, ToolVersions,
            };
            use crate::model::selector::Selector;
            use crate::model::task::{
                BranchSide, Capture, CoverageClaim, CoverageDimension, Diagnostic, ExternalCommand,
                FailedExit, MutationApplicability, MutationEvidence, MutationFailure,
                MutationFailureKind, MutationFailures, Observation, RunSummary, SourceLocation,
                SourcePosition, Task, TaskFailure, TaskOutcome, TaskScope, TerminalState,
                UncoveredItem, UncoveredItems, Withheld,
            };
            use core::num::{NonZeroU8, NonZeroU32, NonZeroUsize};

            #[test]
            fn extended_owners_select_v15_and_refuse_frozen_documents() {
                for argument in [
                    "&str",
                    "&mut Input",
                    "&'a Input",
                    "'static",
                    "Wrapper<&Input>",
                ] {
                    for run in super::selection_owner_runs(argument) {
                        let rendered = run.render().expect("extended evidence must render");
                        assert!(rendered.contains(&format!("From<{argument}>")));
                        assert!(
                            rendered
                                .lines()
                                .all(|line| line.contains("\"schema_version\":15"))
                        );
                        for number in SchemaVersion::V1.number()..SchemaVersion::V15.number() {
                            let schema_version = SchemaVersion::parse(&number.to_string())
                                .expect("schema must parse");
                            let mut legacy = run.clone();
                            legacy.schema_version = schema_version;
                            assert_eq!(
                                legacy.events(),
                                Err(Error::LegacyExtendedOwner { schema_version })
                            );
                            assert_eq!(
                                legacy.render(),
                                Err(Error::LegacyExtendedOwner { schema_version })
                            );
                        }
                    }
                }
            }

            /// A process contract whose evidence requires schema V12.
            pub(in crate::evidence) fn binary_entrypoint_run() -> Run {
                use crate::discover::current::test_binary_entrypoint;
                use crate::model::function::{ModulePath, TargetKind};

                let mut function = key("main");
                function.target.kind = TargetKind::Binary;
                function.module_path = ModulePath::parse("").expect("the root module must parse");
                let target = test_binary_entrypoint(
                    function.target.package.text(),
                    function.target.name.text(),
                );
                assert_eq!(target.key(), &function);
                let task = Task::new(
                    target,
                    TaskScope::TestUnitAndProperty {
                        unit: contracts::<Unit>(&function),
                        property: contracts::<Property>(&function),
                    },
                )
                .expect("both process contracts must compose");
                Run::new(
                    Selector::parse("HEAD~1..HEAD").expect("the selector must parse"),
                    options(),
                    RunSummary::from_outcomes(
                        snapshot('a'),
                        Mode::Test,
                        vec![TaskOutcome {
                            task,
                            state: super::super::passed(),
                        }],
                    )
                    .expect("the process outcome must record"),
                )
            }

            #[test]
            fn refuses_exhaustive_selection_in_every_older_schema() {
                use crate::evidence::RunSelection;
                for number in 1..SchemaVersion::V13.number() {
                    let schema_version = SchemaVersion::parse(&number.to_string())
                        .expect("the legacy schema must parse");
                    let run = Run::selected(
                        RunSelection::AllFunctions {
                            selected: Vec::new(),
                            excluded: Vec::new(),
                        },
                        options(),
                        RunSummary::from_outcomes(snapshot('a'), Mode::Test, Vec::new())
                            .expect("the empty summary must compose"),
                    )
                    .with_schema_version_for_test(schema_version);

                    assert_eq!(
                        run.events(),
                        Err(Error::LegacyAllFunctions { schema_version })
                    );
                }
            }

            #[test]
            fn combined_document_preserves_either_phase_render_refusal() {
                use crate::evidence::{RunSelection, combined_document};

                let phase = |mode| {
                    Run::selected(
                        RunSelection::AllFunctions {
                            selected: Vec::new(),
                            excluded: Vec::new(),
                        },
                        options(),
                        RunSummary::from_outcomes(snapshot('a'), mode, Vec::new())
                            .expect("the empty phase summary must compose"),
                    )
                };
                let legacy_coverage =
                    phase(Mode::Coverage).with_schema_version_for_test(SchemaVersion::V12);
                let coverage = phase(Mode::Coverage);
                let legacy_mutation =
                    phase(Mode::Mutation).with_schema_version_for_test(SchemaVersion::V12);

                assert_eq!(
                    combined_document(&legacy_coverage, None, Some("coverage_failed"), None),
                    Err(Error::LegacyAllFunctions {
                        schema_version: SchemaVersion::V12
                    })
                );
                assert_eq!(
                    combined_document(&coverage, Some(&legacy_mutation), None, None),
                    Err(Error::LegacyAllFunctions {
                        schema_version: SchemaVersion::V12
                    })
                );
            }

            #[test]
            fn refuses_binary_entrypoints_in_every_older_schema() {
                use core::ops::Range;
                let versions: Range<u64> = 1..12;
                for number in versions {
                    let schema_version = SchemaVersion::parse(&number.to_string())
                        .expect("the legacy schema must parse");
                    let run = binary_entrypoint_run().with_schema_version_for_test(schema_version);
                    assert_eq!(
                        run.events(),
                        Err(Error::LegacyBinaryEntrypoint { schema_version })
                    );
                    assert_eq!(
                        run.render(),
                        Err(Error::LegacyBinaryEntrypoint { schema_version })
                    );
                }
            }

            /// One process owner retained only by a changed-function query.
            pub(in crate::evidence) fn binary_entrypoint_selection_run() -> Run {
                use crate::discover::current::FunctionDisposition;
                use crate::evidence::{RunSelection, SelectionFunction};
                let fixture = binary_entrypoint_run();
                let target = fixture
                    .summary
                    .outcomes()
                    .next()
                    .expect("the fixture has one outcome")
                    .task
                    .target()
                    .clone();
                let selection = RunSelection::ChangedFunctions {
                    selector: Selector::parse("HEAD~1..HEAD").expect("the selector must parse"),
                    functions: vec![SelectionFunction {
                        query: "main".to_owned(),
                        target,
                        disposition: FunctionDisposition::OutsideChange,
                    }],
                };
                Run::selected(
                    selection,
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), Mode::Test, Vec::new())
                        .expect("an empty outcome set must compose"),
                )
            }

            #[test]
            fn refuses_selection_only_entrypoints_in_legacy_schemas() {
                use core::ops::Range;

                let versions: Range<u64> = 1..12;
                for number in versions {
                    let schema_version = SchemaVersion::parse(&number.to_string())
                        .expect("the legacy schema must parse");
                    let run = binary_entrypoint_selection_run()
                        .with_schema_version_for_test(schema_version);
                    assert_eq!(
                        run.events(),
                        Err(Error::LegacyBinaryEntrypoint { schema_version })
                    );
                    assert_eq!(
                        run.render(),
                        Err(Error::LegacyBinaryEntrypoint { schema_version })
                    );
                }
                let current = binary_entrypoint_selection_run();
                let rendered = current
                    .render()
                    .expect("the current schema must retain the excluded entrypoint");
                assert!(rendered.contains("\"visibility\":\"binary-entrypoint\""));
                assert!(rendered.contains("outside-change"));
            }

            #[test]
            fn retains_binary_entrypoint_meaning_from_v12() {
                let rendered = binary_entrypoint_run()
                    .with_schema_version_for_test(SchemaVersion::V12)
                    .render()
                    .expect("V12 must represent process contracts");
                assert!(rendered.contains("\"schema_version\":12"));
                assert!(rendered.contains("\"visibility\":\"binary-entrypoint\""));
            }

            /// Canonical JSON for the source-level union boundary.
            const CLAIM_JSON: &str = "{\"boundary\":\"task-target-owned-source-span\",\
             \"generated_function_count\":2,\"kind\":\"source-level-union\"}";

            #[test]
            fn refuses_distinct_tasks_that_share_one_legacy_identity() {
                let run = super::super::legacy_owner_collision(
                    SchemaVersion::V10,
                    "process::Error",
                    "selection::Error",
                );

                let error = run.events().expect_err("the lossy schema must refuse");

                super::super::assert_legacy_owner_collision(
                    &error,
                    SchemaVersion::V10,
                    "process::Error",
                    "selection::Error",
                );
            }

            #[test]
            fn refuses_nested_generic_tasks_that_share_one_legacy_identity() {
                let run = super::super::legacy_owner_collision(
                    SchemaVersion::V10,
                    "Dag<NestedWorkflow<T>>",
                    "RawWorkflow<T>",
                );

                let error = run.events().expect_err("the lossy schema must refuse");

                super::super::assert_legacy_owner_collision(
                    &error,
                    SchemaVersion::V10,
                    "Dag<NestedWorkflow<T>>",
                    "RawWorkflow<T>",
                );
            }

            #[test]
            fn refuses_each_run_wide_legacy_contract_prefix_widening() {
                for schema_version in super::super::LEGACY_SCHEMAS {
                    for (shape, class) in super::super::LEGACY_SCOPE_CASES {
                        for reverse_current_order in [false, true] {
                            let run = super::super::legacy_prefix_relation_run_for_scope(
                                schema_version,
                                shape,
                                class,
                                super::super::LegacyPrefixRelation::Widening,
                                reverse_current_order,
                            );

                            super::super::final_legacy_prefix_widening_assertion(
                                &run,
                                schema_version,
                                class,
                                super::super::LegacyEvidenceEntrypoint::Events,
                                reverse_current_order,
                            );
                        }
                    }
                }
            }

            #[test]
            fn refuses_a_widening_with_an_interposed_projected_sibling() {
                for schema_version in super::super::LEGACY_SCHEMAS {
                    for class in [TestClass::Unit, TestClass::Property] {
                        for reverse_current_order in [false, true] {
                            let run = super::super::legacy_interposed_prefix_widening_run(
                                schema_version,
                                class,
                                reverse_current_order,
                            );

                            super::super::final_interposed_legacy_prefix_widening_assertion(
                                &run,
                                schema_version,
                                class,
                                super::super::LegacyEvidenceEntrypoint::Events,
                                reverse_current_order,
                            );
                        }
                    }
                }
                for class in [TestClass::Unit, TestClass::Property] {
                    for reverse_current_order in [false, true] {
                        super::super::assert_interposed_v11_exactness(
                            super::super::LegacyEvidenceEntrypoint::Events,
                            class,
                            reverse_current_order,
                        );
                    }
                }
            }

            #[test]
            fn preserves_legacy_prefix_controls_and_v11_exactness() {
                for class in [TestClass::Unit, TestClass::Property] {
                    for reverse_current_order in [false, true] {
                        super::super::assert_legacy_prefix_controls(
                            super::super::LegacyEvidenceEntrypoint::Events,
                            class,
                            reverse_current_order,
                        );
                    }
                }
            }

            /// Renders one task with the given mode, scope, and state.
            fn rendered_task(mode: Mode, scope: TaskScope, state: TerminalState) -> String {
                let task = Task::new(target("double"), scope)
                    .expect("a scope naming its own target must build");
                Run::new(
                    Selector::parse("HEAD").expect("the fixture selector must parse"),
                    options(),
                    RunSummary::from_outcomes(
                        snapshot('a'),
                        mode,
                        vec![TaskOutcome { task, state }],
                    )
                    .expect("the fixture outcome must record"),
                )
                .render()
                .expect("the fixed evidence schema must compose")
            }

            /// An empty observation.
            fn observation() -> Observation {
                Observation::captured(
                    Capture::new("", 0).expect("an empty capture records"),
                    Capture::new("", 0).expect("an empty capture records"),
                )
            }

            /// One valid fixture location.
            fn location(start: (u64, u64), end: (u64, u64)) -> SourceLocation {
                SourceLocation::new(
                    SourcePosition::new(start.0, start.1).expect("the fixture start must build"),
                    SourcePosition::new(end.0, end.1).expect("the fixture end must build"),
                )
                .expect("the fixture location must build")
            }

            /// One exact structured mutation candidate at the given line.
            fn mutant(name: &str, line: u64) -> MutationCandidate {
                MutationCandidate::new(
                    RepositoryPath::parse("alpha/src/lib.rs").expect("the path must parse"),
                    Identifier::parse("double").expect("the function must parse"),
                    location((1, 1), (9, 2)),
                    "FnValue".to_owned(),
                    location((line, 5), (line, 6)),
                    name.to_owned(),
                    PackageName::parse("alpha").expect("the package must parse"),
                    "0".to_owned(),
                    "-> u64".to_owned(),
                )
            }

            /// One coverage snapshot carrying exact stable and nightly probes.
            fn coverage_snapshot() -> RepositorySnapshot {
                let stable =
                    ToolProbe::parse(ToolName::Rustc, "rustc 1.97.0 (stable-a1b2c3 2026-07-15)")
                        .expect("the stable fixture probe must parse");
                let nightly = ToolProbe::parse(
                    ToolName::RustcBranchCoverage,
                    "rustc 1.98.0-nightly (nightly-d4e5f6 2026-08-01)",
                )
                .expect("the nightly fixture probe must parse");
                let tools = ToolVersions::from_probes(vec![stable, nightly])
                    .expect("the coverage fixture pins must build");
                snapshot_with_tools('a', tools)
            }

            /// The canonical evidence for the exact coverage probes.
            fn coverage_tools() -> String {
                "[{\"build\":\"(stable-a1b2c3 2026-07-15)\",\"exact\":true,\
             \"name\":\"rustc\",\"reported_name\":\"rustc\",\"version\":\"1.97.0\"},\
             {\"build\":\"(nightly-d4e5f6 2026-08-01)\",\"exact\":true,\
             \"name\":\"rustc-branch-coverage\",\"reported_name\":\"rustc\",\
             \"version\":\"1.98.0-nightly\"}]"
                    .to_owned()
            }

            /// One two-generated-function source-level union.
            fn claim() -> CoverageClaim {
                CoverageClaim::source_level_union(
                    NonZeroUsize::new(2).expect("two generated functions is positive"),
                )
            }

            /// The coverage task shared by passing and failing fixtures.
            fn coverage_task() -> Task {
                let function = key("double");
                Task::new(
                    target("double"),
                    TaskScope::CoverageUnit {
                        unit: contracts::<Unit>(&function),
                    },
                )
                .expect("the coverage task must build")
            }

            /// One run carrying the given coverage terminal state.
            fn coverage_run(state: TerminalState) -> Run {
                let outcome = TaskOutcome {
                    task: coverage_task(),
                    state,
                };
                Run::new(
                    Selector::parse("HEAD").expect("the fixture selector must parse"),
                    options(),
                    RunSummary::from_outcomes(coverage_snapshot(), Mode::Coverage, vec![outcome])
                        .expect("the fixture outcome must record"),
                )
            }

            /// One passing coverage-unit run.
            fn coverage_pass() -> Run {
                coverage_run(TerminalState::Passed {
                    observation: Observation::blank().with_coverage_claim(claim()),
                })
            }

            /// One failed coverage-unit run with two exact findings.
            fn coverage_failure() -> Run {
                let first = UncoveredItem {
                    dimension: CoverageDimension::Function,
                    location: location((3, 2), (7, 4)),
                };
                let branch = UncoveredItem {
                    dimension: CoverageDimension::Branch {
                        side: BranchSide::NotTaken,
                    },
                    location: location((4, 1), (4, 9)),
                };
                coverage_run(TerminalState::Failed {
                    observation: Observation::blank().with_coverage_claim(claim()),
                    failure: TaskFailure::UncoveredItems {
                        findings: UncoveredItems::new(first, vec![branch]),
                    },
                })
            }

            /// The mutation task shared by verdict and refusal fixtures.
            fn mutation_task() -> Task {
                let function = key("double");
                Task::new(
                    target("double"),
                    TaskScope::MutationUnit {
                        unit: contracts::<Unit>(&function),
                    },
                )
                .expect("the mutation task must build")
            }

            /// One mutation run carrying the given terminal state.
            fn mutation_run_with(state: TerminalState) -> Run {
                let outcome = TaskOutcome {
                    task: mutation_task(),
                    state,
                };
                Run::new(
                    Selector::parse("HEAD").expect("the fixture selector must parse"),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), Mode::Mutation, vec![outcome])
                        .expect("the mutation outcome must record"),
                )
            }

            /// One passing mutation run with the given non-gating evidence.
            fn mutation_pass(
                caught: Vec<MutationCandidate>,
                unviable: Vec<MutationCandidate>,
            ) -> Run {
                mutation_run_with(TerminalState::Passed {
                    observation: Observation::blank()
                        .with_mutation_evidence(MutationEvidence::new(caught, unviable)),
                })
            }

            /// One mutation run with distinct caught and unviable candidates.
            fn mutation_run() -> Run {
                mutation_pass(vec![mutant("caught", 2)], vec![mutant("unviable", 3)])
            }

            /// One rendered event field.
            fn field(event: &Event, name: &str) -> String {
                event
                    .object()
                    .get(&Key::parse(name).expect("the fixture key must parse"))
                    .map(Value::render)
                    .expect("the fixture event must carry the field")
            }

            /// The rendered lines of one run.
            fn lines(selector: &str, head: char, tasks: &[&str]) -> Vec<String> {
                run(selector, head, tasks)
                    .render()
                    .expect("the fixture evidence composes")
                    .lines()
                    .map(str::to_owned)
                    .collect()
            }

            #[test]
            fn v1_schema_bytes_remain_exact() {
                let rendered = run("HEAD", 'a', &[])
                    .with_schema_version_for_test(SchemaVersion::V1)
                    .render()
                    .expect("the V1 fixture evidence composes");

                assert_eq!(
                    rendered,
                    "{\"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"event\":\"run_summary\",\"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\
                 \"run_id\":\"4d5e81416bb13da36160d8245aa4d4a8\",\
                 \"schema_version\":1,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":0,\
                 \"tasks\":[],\"tools\":[{\"name\":\"rustc\",\
                 \"version\":\"1.97.0\"}],\"verdict\":\"empty_selection\"}\n"
                );
            }

            #[test]
            fn ordinary_completion_renders_exact_v2_finalization() {
                let rendered = run("HEAD", 'a', &[])
                    .with_schema_version_for_test(SchemaVersion::V2)
                    .render()
                    .expect("the V2 fixture evidence composes");

                assert_eq!(
                    rendered,
                    "{\"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"event\":\"run_summary\",\"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\"retained_artifacts\":[],\
                 \"run_id\":\"4d5e81416bb13da36160d8245aa4d4a8\",\
                 \"schema_version\":2,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":0,\
                 \"tasks\":[],\"termination\":\"completed\",\
                 \"tools\":[{\"name\":\"rustc\",\"version\":\"1.97.0\"}],\
                 \"verdict\":\"empty_selection\"}\n"
                );
            }

            #[test]
            fn cleanup_refusal_renders_exactly_one_retained_root() {
                let retained =
                    AbsolutePath::parse("/tmp/retained").expect("the fixture path must parse");
                let rendered = run("HEAD", 'a', &[])
                    .after_cleanup_refusal(RunTermination::Interrupted, retained)
                    .with_schema_version_for_test(SchemaVersion::V2)
                    .render()
                    .expect("the retained fixture evidence composes");

                assert_eq!(
                    rendered,
                    "{\"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"event\":\"run_summary\",\"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\"retained_artifacts\":[\
                 \"/tmp/retained\"],\
                 \"run_id\":\"4d5e81416bb13da36160d8245aa4d4a8\",\
                 \"schema_version\":2,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":0,\
                 \"tasks\":[],\"termination\":\"interrupted\",\
                 \"tools\":[{\"name\":\"rustc\",\"version\":\"1.97.0\"}],\
                 \"verdict\":\"empty_selection\"}\n"
                );
            }

            #[test]
            fn interruption_canonicalizes_retained_artifact_paths() {
                let retained = vec![
                    AbsolutePath::parse("/tmp/z").expect("the fixture path must parse"),
                    AbsolutePath::parse("/tmp/a").expect("the fixture path must parse"),
                    AbsolutePath::parse("/tmp/z").expect("the fixture path must parse"),
                ];
                let rendered = run("HEAD", 'a', &[])
                    .with_finalization_for_test(RunTermination::Interrupted, retained)
                    .with_schema_version_for_test(SchemaVersion::V2)
                    .render()
                    .expect("the interrupted fixture evidence composes");

                assert_eq!(
                    rendered,
                    "{\"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"event\":\"run_summary\",\"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\"retained_artifacts\":[\
                 \"/tmp/a\",\"/tmp/z\"],\
                 \"run_id\":\"4d5e81416bb13da36160d8245aa4d4a8\",\
                 \"schema_version\":2,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":0,\
                 \"tasks\":[],\"termination\":\"interrupted\",\
                 \"tools\":[{\"name\":\"rustc\",\"version\":\"1.97.0\"}],\
                 \"verdict\":\"empty_selection\"}\n"
                );
            }

            #[test]
            fn ordinary_completion_renders_exact_v3_finalization() {
                let rendered = run("HEAD", 'a', &[])
                    .with_schema_version_for_test(SchemaVersion::V3)
                    .render()
                    .expect("the V3 fixture evidence composes");

                assert_eq!(
                    rendered,
                    "{\"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"event\":\"run_summary\",\"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\"retained_artifacts\":[],\
                 \"run_id\":\"4d5e81416bb13da36160d8245aa4d4a8\",\
                 \"schema_version\":3,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":0,\
                 \"tasks\":[],\"termination\":\"completed\",\
                 \"tools\":[{\"name\":\"rustc\",\"version\":\"1.97.0\"}],\
                 \"verdict\":\"empty_selection\"}\n"
                );
            }

            #[test]
            fn ordinary_completion_renders_exact_v4_phases() {
                let rendered = run("HEAD", 'a', &[])
                    .with_schema_version_for_test(SchemaVersion::V4)
                    .render()
                    .expect("the V4 fixture evidence composes");

                assert_eq!(
                    rendered,
                    "{\"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"cleanup\":{\"state\":\"removed\"},\
                 \"event\":\"run_summary\",\"execution\":{\"state\":\"completed\"},\
                 \"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\
                 \"postflight\":{\"state\":\"stable\"},\
                 \"run_id\":\"4d5e81416bb13da36160d8245aa4d4a8\",\
                 \"schema_version\":4,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":0,\
                 \"tasks\":[],\"termination\":\"completed\",\
                 \"tools\":[{\"name\":\"rustc\",\"version\":\"1.97.0\"}],\
                 \"verdict\":\"empty_selection\"}\n"
                );
            }

            #[test]
            fn v4_preserves_combined_phase_refusals_without_a_retained_path() {
                let rendered = run("HEAD", 'a', &[])
                    .after_execution_refusal(FailureClass::Tooling, "report collection refused")
                    .after_postflight_refusal(FailureClass::Repository, "checkout drifted")
                    .after_unverified_cleanup(
                        RunTermination::Indeterminate,
                        "retention could not be proven",
                    )
                    .with_schema_version_for_test(SchemaVersion::V4)
                    .render()
                    .expect("the combined V4 evidence composes");

                assert!(rendered.contains(
                "\"cleanup\":{\"failure\":{\"class\":\"repository\",\"detail\":\"retention could not be proven\"},\"state\":\"unverified\"}"
            ));
                assert!(rendered.contains(
                "\"execution\":{\"failure\":{\"class\":\"tooling\",\"detail\":\"report collection refused\"},\"state\":\"refused\"}"
            ));
                assert!(rendered.contains(
                "\"postflight\":{\"failure\":{\"class\":\"repository\",\"detail\":\"checkout drifted\"},\"state\":\"refused\"}"
            ));
                assert!(rendered.contains("\"termination\":\"indeterminate\""));
                assert!(!rendered.contains("retained_artifacts"));
            }

            #[test]
            fn v4_cleanup_refusal_names_only_the_proven_retained_root() {
                let retained =
                    AbsolutePath::parse("/tmp/retained").expect("the fixture path must parse");
                let rendered = run("HEAD", 'a', &[])
                    .after_cleanup_refusal(RunTermination::Interrupted, retained)
                    .with_schema_version_for_test(SchemaVersion::V4)
                    .render()
                    .expect("the retained V4 evidence composes");

                assert!(rendered.contains(
                "\"cleanup\":{\"retained_artifacts\":[\"/tmp/retained\"],\"state\":\"retained\"}"
            ));
                assert!(rendered.contains("\"termination\":\"interrupted\""));
            }

            #[test]
            fn v4_task_refusal_has_no_fabricated_observation() {
                let outcome = TaskOutcome {
                    task: task("double"),
                    state: TerminalState::Refused {
                        class: FailureClass::Tooling,
                        detail: Diagnostic::bounded("runner setup refused"),
                    },
                };
                let rendered = Run::new(
                    Selector::parse("HEAD").expect("the fixture selector must parse"),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), Mode::Test, vec![outcome])
                        .expect("the refused outcome must record"),
                )
                .with_schema_version_for_test(SchemaVersion::V4)
                .render()
                .expect("the refused V4 evidence must compose");
                let task = rendered.lines().next().expect("one task event must exist");

                assert!(task.contains("\"state\":\"refused\""));
                assert!(task.contains(
                "\"failure\":{\"class\":\"tooling\",\"detail\":\"runner setup refused\",\"kind\":\"runner-failure\"}"
            ));
                assert!(!task.contains("\"observation\""));
            }

            #[test]
            fn v5_signal_failure_renders_exact_task_and_completed_summary() {
                let outcome = TaskOutcome {
                    task: task("double"),
                    state: TerminalState::Failed {
                        observation: Observation::blank(),
                        failure: TaskFailure::ChildExit {
                            exit: FailedExit::Signal {
                                signal: NonZeroU8::new(9).expect("nine is non-zero"),
                            },
                        },
                    },
                };
                let evidence = Run::new(
                    Selector::parse("HEAD").expect("the fixture selector must parse"),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), Mode::Test, vec![outcome])
                        .expect("the signal outcome must record"),
                )
                .with_schema_version_for_test(SchemaVersion::V5);

                let rendered = evidence.render().expect("the signal evidence must compose");

                assert_eq!(
                    rendered,
                    "{\"cargo_execution_inputs\":{\"configuration_graph\":\
                 \"8c121cb567651155f759653fc335d179\",\
                 \"inherited_environment\":\"82f61284d5625258e773499164e98352\",\
                 \"source_lock\":\"a4f4f7aaae161e43e4ed7536ad8f9be2\"},\
                 \"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"contracts\":[{\"class\":\"unit\",\
                 \"prefix\":\"model::tests::double\",\"test_count\":1},\
                 {\"class\":\"property\",\
                 \"prefix\":\"model::proptests::double\",\"test_count\":1}],\
                 \"event\":\"task_observation\",\"fail_fast\":false,\
                 \"failure\":{\"class\":\"verification\",\
                 \"exit\":\"signal 9\",\"kind\":\"child-exit\"},\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\"observation\":{\"stderr\":{\
                 \"retained\":\"\",\"total_bytes\":0,\"truncated\":false},\
                 \"stdout\":{\"retained\":\"\",\"total_bytes\":0,\
                 \"truncated\":false}},\
                 \"run_id\":\"5d39e6977e7efce7b7c06962bef3be1f\",\
                 \"schema_version\":5,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"state\":\"failed\",\
                 \"target\":\"model::double\",\"target_detail\":{\
                 \"cargo_target\":\"rust-test-isolator\",\"file\":\"src/lib.rs\",\
                 \"function_kind\":\"free-function\",\"module_path\":\"model\",\
                 \"package\":\"rust-test-isolator\",\"span_end\":32,\
                 \"span_start\":0,\"target_kind\":\"lib\",\
                 \"visibility\":\"public\"},\"task_id\":\"model::double#test\",\
                 \"task_kind\":\"test\",\"tools\":[{\"name\":\"rustc\",\
                 \"version\":\"1.97.0\"}]}\n\
                 {\"cargo_execution_inputs\":{\"configuration_graph\":\
                 \"8c121cb567651155f759653fc335d179\",\
                 \"inherited_environment\":\"82f61284d5625258e773499164e98352\",\
                 \"source_lock\":\"a4f4f7aaae161e43e4ed7536ad8f9be2\"},\
                 \"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"cleanup\":{\"state\":\"removed\"},\
                 \"event\":\"run_summary\",\"execution\":{\"state\":\"completed\"},\
                 \"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\
                 \"postflight\":{\"state\":\"stable\"},\
                 \"run_id\":\"5d39e6977e7efce7b7c06962bef3be1f\",\
                 \"schema_version\":5,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":1,\
                 \"tasks\":[{\"failure_class\":\"verification\",\
                 \"state\":\"failed\",\"task_id\":\"model::double#test\",\
                 \"task_kind\":\"test\"}],\"termination\":\"completed\",\
                 \"tools\":[{\"name\":\"rustc\",\"version\":\"1.97.0\"}],\
                 \"verdict\":\"failed\"}\n"
                );
            }

            #[test]
            fn v6_task_failure_names_the_exact_command_and_corrective_context() {
                let observation = Observation::blank().with_command(ExternalCommand::new(
                    "cargo".to_owned(),
                    vec![
                        "nextest".to_owned(),
                        "run".to_owned(),
                        "--locked".to_owned(),
                    ],
                ));
                let outcome = TaskOutcome {
                    task: task("double"),
                    state: TerminalState::Failed {
                        observation,
                        failure: TaskFailure::ChildExit {
                            exit: FailedExit::Signal {
                                signal: NonZeroU8::new(9).expect("nine is non-zero"),
                            },
                        },
                    },
                };
                let events = Run::new(
                    Selector::parse("HEAD").expect("the fixture selector must parse"),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), Mode::Test, vec![outcome])
                        .expect("the signal outcome must record"),
                )
                .with_schema_version_for_test(SchemaVersion::V6)
                .events()
                .expect("the V6 evidence must compose");
                let task = events.first().expect("one task event must exist");
                assert_eq!(
                    field(task, "failure"),
                    "{\"checked\":\"the selected external verification command completed \
                 successfully\",\"class\":\"verification\",\"command\":{\"arguments\":\
                 [\"nextest\",\"run\",\"--locked\"],\"program\":\"cargo\",\"state\":\
                 \"attempted\"},\"exit\":\"signal 9\",\"found\":\"signal 9\",\"kind\":\
                 \"child-exit\",\"remedy\":\"inspect the bounded observation, repair the \
                 selected tests or invocation, and rerun this exact task\",\"target\":\
                 \"model::double\",\"task_kind\":\"test\",\"tools\":[{\"name\":\"rustc\",\
                 \"version\":\"1.97.0\"}]}"
                );
            }

            #[test]
            fn v6_task_refusal_states_that_no_command_was_observed() {
                let outcome = TaskOutcome {
                    task: task("double"),
                    state: TerminalState::Refused {
                        class: FailureClass::Tooling,
                        detail: Diagnostic::bounded("runner setup refused"),
                    },
                };
                let events = Run::new(
                    Selector::parse("HEAD").expect("the fixture selector must parse"),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), Mode::Test, vec![outcome])
                        .expect("the refusal must record"),
                )
                .with_schema_version_for_test(SchemaVersion::V6)
                .events()
                .expect("the V6 refusal must compose");
                let task = events.first().expect("one task event must exist");
                let failure: serde_json::Value = serde_json::from_str(&field(task, "failure"))
                    .expect("the failure object must parse");

                assert_eq!(
                    failure
                        .pointer("/command/state")
                        .and_then(serde_json::Value::as_str),
                    Some("not-observed")
                );
                assert_eq!(
                    failure
                        .pointer("/checked")
                        .and_then(serde_json::Value::as_str),
                    Some("the task runner reached an observable child result")
                );
                assert_eq!(
                    failure
                        .pointer("/found")
                        .and_then(serde_json::Value::as_str),
                    Some("runner setup refused")
                );
                assert_eq!(
                    failure
                        .pointer("/target")
                        .and_then(serde_json::Value::as_str),
                    Some("model::double")
                );
                assert_eq!(
                    failure
                        .pointer("/task_kind")
                        .and_then(serde_json::Value::as_str),
                    Some("test")
                );
                assert!(failure.pointer("/tools/0/version").is_some());
                assert!(failure.pointer("/remedy").is_some());
            }

            #[test]
            fn v7_failure_contains_structured_function_and_contract_identity() {
                let outcome = TaskOutcome {
                    task: task("double"),
                    state: TerminalState::Refused {
                        class: FailureClass::Tooling,
                        detail: Diagnostic::bounded("runner setup refused"),
                    },
                };
                let events = Run::new(
                    Selector::parse("HEAD").expect("the fixture selector must parse"),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), Mode::Test, vec![outcome])
                        .expect("the refusal must record"),
                )
                .with_schema_version_for_test(SchemaVersion::V7)
                .events()
                .expect("the V7 refusal must compose");
                let failure: serde_json::Value = serde_json::from_str(&field(
                    events.first().expect("one task event must exist"),
                    "failure",
                ))
                .expect("the V7 failure must parse");

                assert_eq!(
                    failure
                        .pointer("/target_detail/package")
                        .and_then(serde_json::Value::as_str),
                    Some("rust-test-isolator")
                );
                assert_eq!(
                    failure
                        .pointer("/target_detail/cargo_target")
                        .and_then(serde_json::Value::as_str),
                    Some("rust-test-isolator")
                );
                assert_eq!(
                    failure
                        .pointer("/contracts/0/class")
                        .and_then(serde_json::Value::as_str),
                    Some("unit")
                );
                assert_eq!(
                    failure
                        .pointer("/contracts/1/class")
                        .and_then(serde_json::Value::as_str),
                    Some("property")
                );
            }

            #[test]
            fn v6_skipped_tests_state_the_counted_fact_and_remedy() {
                let outcome = TaskOutcome {
                    task: task("double"),
                    state: TerminalState::Failed {
                        observation: Observation::blank(),
                        failure: TaskFailure::SkippedRequiredTests {
                            count: NonZeroU32::new(2).expect("two skipped tests is non-zero"),
                        },
                    },
                };
                let events = Run::new(
                    Selector::parse("HEAD").expect("the fixture selector must parse"),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), Mode::Test, vec![outcome])
                        .expect("the skipped outcome must record"),
                )
                .with_schema_version_for_test(SchemaVersion::V6)
                .events()
                .expect("the V6 failure must compose");
                let task = events.first().expect("one task event must exist");
                let failure: serde_json::Value = serde_json::from_str(&field(task, "failure"))
                    .expect("the failure object must parse");

                assert_eq!(
                    failure
                        .pointer("/checked")
                        .and_then(serde_json::Value::as_str),
                    Some("every required selected test executed")
                );
                assert_eq!(
                    failure
                        .pointer("/found")
                        .and_then(serde_json::Value::as_str),
                    Some("2 required selected tests were skipped")
                );
                assert_eq!(
                    failure
                        .pointer("/remedy")
                        .and_then(serde_json::Value::as_str),
                    Some(
                        "remove the skip or ignore condition so every required selected test executes"
                    )
                );
            }

            #[test]
            fn terminal_phases_appear_only_on_the_run_summary() {
                let events = run("HEAD", 'a', &["double"])
                    .events()
                    .expect("the fixture evidence composes");
                let task = events.first().expect("the task event must exist");
                let summary = events.last().expect("the summary event must exist");
                let termination = Key::parse("termination").expect("the key must parse");
                let cleanup = Key::parse("cleanup").expect("the key must parse");

                assert_eq!(task.object().get(&termination), None);
                assert_eq!(task.object().get(&cleanup), None);
                assert_eq!(
                    summary.object().get(&termination).map(Value::render),
                    Some("\"completed\"".to_owned())
                );
                assert_eq!(
                    summary.object().get(&cleanup).map(Value::render),
                    Some("{\"state\":\"removed\"}".to_owned())
                );
            }

            #[test]
            fn an_empty_plan_renders_only_the_summary() {
                let rendered = lines("HEAD", 'a', &[]);
                assert_eq!(rendered.len(), 1);
                assert!(
                    rendered
                        .concat()
                        .contains("\"verdict\":\"empty_selection\"")
                );
            }

            #[test]
            fn exposes_its_schema_and_composed_events() {
                let composed = run("HEAD", 'a', &["double"]);
                let events = composed.events().expect("the fixed schema must compose");
                assert_eq!(composed.schema_version(), SchemaVersion::CURRENT);
                assert_eq!(events.len(), 2);
                assert!(
                    !events
                        .first()
                        .expect("one task event must exist")
                        .object()
                        .is_empty()
                );
            }

            #[test]
            fn renders_each_non_default_contract_scope() {
                let function = key("double");
                let cases = [
                    (
                        Mode::Coverage,
                        TaskScope::CoverageUnit {
                            unit: contracts::<Unit>(&function),
                        },
                    ),
                    (
                        Mode::Coverage,
                        TaskScope::CoverageProperty {
                            property: contracts::<Property>(&function),
                        },
                    ),
                    (
                        Mode::Mutation,
                        TaskScope::MutationUnit {
                            unit: contracts::<Unit>(&function),
                        },
                    ),
                    (
                        Mode::Mutation,
                        TaskScope::MutationProperty {
                            property: contracts::<Property>(&function),
                        },
                    ),
                ];
                for (mode, scope) in cases {
                    let state = if mode == Mode::Coverage {
                        TerminalState::Passed {
                            observation: Observation::blank().with_coverage_claim(claim()),
                        }
                    } else {
                        TerminalState::NotApplicable {
                            reason: MutationApplicability::NoGeneratedMutants,
                        }
                    };
                    assert!(rendered_task(mode, scope, state).contains("\"contracts\""));
                }
            }

            #[test]
            fn renders_failed_and_withheld_tasks() {
                let function = key("double");
                let failed = rendered_task(
                    Mode::Test,
                    TaskScope::TestUnitAndProperty {
                        unit: contracts::<Unit>(&function),
                        property: contracts::<Property>(&function),
                    },
                    TerminalState::Failed {
                        observation: observation(),
                        failure: TaskFailure::ZeroTestsSelected,
                    },
                );
                let withheld = rendered_task(
                    Mode::Test,
                    TaskScope::TestUnitAndProperty {
                        unit: contracts::<Unit>(&function),
                        property: contracts::<Property>(&function),
                    },
                    TerminalState::Withheld {
                        reason: Withheld::Cancelled,
                    },
                );
                assert!(failed.contains("\"failure\""));
                assert!(withheld.contains("\"state\":\"cancelled\""));
            }

            #[test]
            fn every_planned_task_gets_one_observation_line() {
                assert_eq!(lines("HEAD", 'a', &["double", "triple"]).len(), 3);
            }

            #[test]
            fn the_summary_is_the_last_line() {
                let rendered = lines("HEAD", 'a', &["double"]);
                let last = rendered.last().expect("a run renders at least one line");
                assert!(last.contains("\"event\":\"run_summary\""));
            }

            #[test]
            fn every_line_carries_the_schema_version() {
                let expected = format!("\"schema_version\":{}", SchemaVersion::CURRENT.number());
                assert!(
                    lines("HEAD", 'a', &["double"])
                        .iter()
                        .all(|line| line.contains(&expected))
                );
            }

            #[test]
            fn every_line_carries_the_head_and_the_selector() {
                let rendered = lines("main..", 'a', &["double"]);
                assert!(
                    rendered
                        .iter()
                        .all(|line| line.contains("\"selector\":\"main..\""))
                );
                assert!(rendered.iter().all(|line| line.contains("\"head\":\"aaaa")));
            }

            #[test]
            fn every_line_carries_the_pinned_tool_versions() {
                assert!(
                    lines("HEAD", 'a', &["double"])
                        .iter()
                        .all(|line| line.contains("{\"name\":\"rustc\",\"version\":\"1.97.0\"}"))
                );
            }

            #[test]
            fn observations_precede_the_summary_in_canonical_plan_order() {
                let rendered = lines("HEAD", 'a', &["beta", "alpha"]);
                let first = rendered.first().expect("a run renders its first task");
                assert!(first.contains("\"task_id\":\"model::alpha#test\""));
            }

            #[test]
            fn a_permuted_plan_renders_identically() {
                assert_eq!(
                    lines("HEAD", 'a', &["alpha", "beta"]),
                    lines("HEAD", 'a', &["beta", "alpha"])
                );
            }

            #[test]
            fn every_line_is_a_single_line_object() {
                assert!(
                    lines("HEAD", 'a', &["double"])
                        .iter()
                        .all(|line| line.starts_with('{') && line.ends_with('}'))
                );
            }

            #[test]
            fn a_passing_plan_reports_a_passing_verdict() {
                let rendered = lines("HEAD", 'a', &["double"]);
                let last = rendered.last().expect("a run renders at least one line");
                assert!(last.contains("\"verdict\":\"passed\""));
            }
            #[test]
            fn a_pre_observation_refusal_is_named_as_a_runner_failure() {
                let failure = TaskFailure::RunnerFailure {
                    class: FailureClass::Tooling,
                    detail: Diagnostic::bounded("cargo-nextest could not start"),
                };

                let rendered = failed(&failure).render();

                assert_eq!(
                    rendered,
                    "{\"class\":\"tooling\",\"detail\":\"cargo-nextest could not start\",\
                 \"kind\":\"runner-failure\"}"
                );
            }

            #[test]
            fn default_mode_omits_the_coverage_claim() {
                let events = run("HEAD", 'a', &["double"])
                    .events()
                    .expect("the fixture evidence must compose");
                let task = events.first().expect("the task event must exist");
                let summary = events.last().expect("the summary event must exist");
                let claim = Key::parse("coverage_claim").expect("the claim key must parse");

                assert_eq!(task.object().get(&claim), None);
                assert_eq!(
                    field(summary, "tasks"),
                    "[{\"state\":\"passed\",\"task_id\":\"model::double#test\",\
                 \"task_kind\":\"test\"}]"
                );
            }

            #[test]
            fn propagates_a_task_claim_composition_refusal() {
                let mut refuse = |_claim| {
                    Err(Error::IntegerOutOfRange {
                        domain: "generated function count",
                        value: 2,
                    })
                };

                let error = coverage_pass()
                    .composed_events(&mut refuse)
                    .expect_err("a task claim refusal must propagate");

                assert!(matches!(error, Error::IntegerOutOfRange { .. }));
            }

            #[test]
            fn propagates_a_summary_claim_composition_refusal() {
                let mut calls: u8 = 0;
                let mut refuse_second = |claim| {
                    calls = calls.wrapping_add(1);
                    if calls == 1 {
                        coverage_claim(claim)
                    } else {
                        Err(Error::IntegerOutOfRange {
                            domain: "generated function count",
                            value: 2,
                        })
                    }
                };

                let error = coverage_pass()
                    .composed_events(&mut refuse_second)
                    .expect_err("a summary claim refusal must propagate");

                assert!(matches!(error, Error::IntegerOutOfRange { .. }));
            }

            #[test]
            fn rendering_propagates_a_claim_composition_refusal() {
                let mut refuse = |_claim| {
                    Err(Error::IntegerOutOfRange {
                        domain: "generated function count",
                        value: 2,
                    })
                };

                let error = coverage_pass()
                    .render_with(&mut refuse)
                    .expect_err("a rendering refusal must propagate");

                assert!(matches!(error, Error::IntegerOutOfRange { .. }));
            }

            #[test]
            fn mutation_scopes_render_their_exact_contract_class() {
                let function = key("double");
                let unit = super::super::super::contracts(
                    SchemaVersion::CURRENT,
                    &TaskScope::MutationUnit {
                        unit: contracts::<Unit>(&function),
                    },
                )
                .render();
                let property = super::super::super::contracts(
                    SchemaVersion::CURRENT,
                    &TaskScope::MutationProperty {
                        property: contracts::<Property>(&function),
                    },
                )
                .render();

                assert_eq!(
                    (unit, property),
                    (
                        "[{\"class\":\"unit\",\"prefix\":\"model::tests::double\",\
                     \"test_count\":1}]"
                            .to_owned(),
                        "[{\"class\":\"property\",\"prefix\":\"model::proptests::double\",\
                     \"test_count\":1}]"
                            .to_owned(),
                    )
                );
            }

            #[test]
            fn mutation_verdict_evidence_is_identical_in_task_and_summary() {
                let events = mutation_run()
                    .events()
                    .expect("the mutation evidence must compose");
                let task = events.first().expect("the mutation task event must exist");
                let summary = events
                    .last()
                    .expect("the mutation summary event must exist");
                let key = Key::parse("mutation_evidence").expect("the evidence key must parse");
                let evidence = task.object().get(&key).map(Value::render);
                let tasks = field(summary, "tasks");
                let expected_evidence = "{\"caught\":{\"count\":1,\"items\":[{\"file\":\
                \"alpha/src/lib.rs\",\"function\":\"double\",\"function_span\":{\
                \"end_exclusive\":{\"column\":2,\"line\":9},\"start\":{\"column\":1,\
                \"line\":1}},\"genre\":\"FnValue\",\"mutation_span\":{\"end_exclusive\":{\
                \"column\":6,\"line\":2},\"start\":{\"column\":5,\"line\":2}},\
                \"name\":\"caught\",\"package\":\"alpha\",\"replacement\":\"0\",\
                \"return_type\":\"-> u64\"}]},\"unviable\":{\"count\":1,\"items\":[{\
                \"file\":\"alpha/src/lib.rs\",\"function\":\"double\",\
                \"function_span\":{\"end_exclusive\":{\"column\":2,\"line\":9},\
                \"start\":{\"column\":1,\"line\":1}},\"genre\":\"FnValue\",\
                \"mutation_span\":{\"end_exclusive\":{\"column\":6,\"line\":3},\
                \"start\":{\"column\":5,\"line\":3}},\"name\":\"unviable\",\
                \"package\":\"alpha\",\"replacement\":\"0\",\"return_type\":\"-> u64\"}]}}";
                let expected_tasks = format!(
                    "[{{\"mutation_evidence\":{expected_evidence},\"state\":\"passed\",\
                 \"task_id\":\"model::double#mutation-unit\",\
                 \"task_kind\":\"mutation-unit\"}}]"
                );

                assert_eq!(
                    (evidence, tasks),
                    (Some(expected_evidence.to_owned()), expected_tasks)
                );
            }

            #[test]
            fn mutation_candidate_counts_and_order_are_preserved() {
                let run = mutation_pass(
                    vec![mutant("caught-second", 4), mutant("caught-first", 2)],
                    vec![mutant("unviable-second", 5), mutant("unviable-first", 3)],
                );

                let events = run.events().expect("the mutation evidence must compose");
                let task = events.first().expect("the mutation task event must exist");
                let summary = events
                    .last()
                    .expect("the mutation summary event must exist");
                let task_evidence: serde_json::Value =
                    serde_json::from_str(&field(task, "mutation_evidence"))
                        .expect("the task evidence must parse");
                let summary_tasks: serde_json::Value =
                    serde_json::from_str(&field(summary, "tasks"))
                        .expect("the summary tasks must parse");
                let summary_evidence = summary_tasks
                    .pointer("/0/mutation_evidence")
                    .expect("the summary evidence must exist");
                let expected_count: u64 = 2;
                let observed = (
                    task_evidence
                        .pointer("/caught/count")
                        .and_then(serde_json::Value::as_u64),
                    task_evidence
                        .pointer("/caught/items/0/name")
                        .and_then(serde_json::Value::as_str),
                    task_evidence
                        .pointer("/caught/items/1/name")
                        .and_then(serde_json::Value::as_str),
                    task_evidence
                        .pointer("/unviable/count")
                        .and_then(serde_json::Value::as_u64),
                    task_evidence
                        .pointer("/unviable/items/0/name")
                        .and_then(serde_json::Value::as_str),
                    task_evidence
                        .pointer("/unviable/items/1/name")
                        .and_then(serde_json::Value::as_str),
                    summary_evidence == &task_evidence,
                );

                assert_eq!(
                    observed,
                    (
                        Some(expected_count),
                        Some("caught-second"),
                        Some("caught-first"),
                        Some(expected_count),
                        Some("unviable-second"),
                        Some("unviable-first"),
                        true,
                    )
                );
            }

            #[test]
            fn no_generated_mutants_is_explicit_in_task_and_summary_evidence() {
                let events = mutation_run_with(TerminalState::NotApplicable {
                    reason: MutationApplicability::NoGeneratedMutants,
                })
                .events()
                .expect("the mutation applicability evidence must compose");
                let task = events.first().expect("the mutation task event must exist");
                let summary = events.last().expect("the mutation summary must exist");
                let expected = "{\"candidate_count\":0,\"reason\":\"no_generated_mutants\",\
                \"status\":\"not_applicable\"}";

                assert_eq!(field(task, "mutation_applicability"), expected);
                assert_eq!(field(task, "state"), "\"not_applicable\"");
                assert_eq!(field(summary, "verdict"), "\"not_applicable\"");
                assert_eq!(
                    field(summary, "tasks"),
                    format!(
                        "[{{\"mutation_applicability\":{expected},\"state\":\"not_applicable\",\
                     \"task_id\":\"model::double#mutation-unit\",\
                     \"task_kind\":\"mutation-unit\"}}]"
                    )
                );
            }

            #[test]
            fn v9_projects_no_generated_mutants_to_its_frozen_empty_verdict() {
                let run = mutation_run_with(TerminalState::NotApplicable {
                    reason: MutationApplicability::NoGeneratedMutants,
                })
                .with_schema_version_for_test(SchemaVersion::V9);
                let rendered = run
                    .render()
                    .expect("the complete legacy JSONL document must render");
                let events = run
                    .events()
                    .expect("the legacy mutation applicability projection must compose");
                let task = events.first().expect("the mutation task event must exist");
                let summary = events.last().expect("the mutation summary must exist");
                let empty_evidence = "{\"caught\":{\"count\":0,\"items\":[]},\"unviable\":{\
                \"count\":0,\"items\":[]}}";

                assert_eq!(field(task, "schema_version"), "9");
                assert_eq!(field(task, "state"), "\"passed\"");
                assert_eq!(
                    field(task, "observation"),
                    "{\"stderr\":{\"retained\":\"\",\"total_bytes\":0,\"truncated\":false},\
                 \"stdout\":{\"retained\":\"\",\"total_bytes\":0,\"truncated\":false}}"
                );
                assert_eq!(field(task, "mutation_evidence"), empty_evidence);
                assert_eq!(field(summary, "verdict"), "\"passed\"");
                assert_eq!(
                    field(summary, "tasks"),
                    format!(
                        "[{{\"mutation_evidence\":{empty_evidence},\"state\":\"passed\",\
                     \"task_id\":\"model::double#mutation-unit\",\
                     \"task_kind\":\"mutation-unit\"}}]"
                    )
                );
                let applicability =
                    Key::parse("mutation_applicability").expect("the applicability key must parse");
                assert_eq!(task.object().get(&applicability), None);
                assert!(!field(summary, "tasks").contains("mutation_applicability"));
                assert_eq!(
                    (
                        rendered.len(),
                        Digest::of_bytes(rendered.as_bytes()).to_string()
                    ),
                    (2302, "0dfa456358c032555b225bb6b0b96685".to_owned()),
                    "the complete canonical schema-V9 JSONL bytes must stay frozen"
                );
            }

            #[test]
            fn mutation_failure_retains_gating_and_non_gating_evidence() {
                let finding = MutationFailure {
                    candidate: mutant("survivor", 4),
                    kind: MutationFailureKind::Surviving,
                };
                let run = mutation_run_with(TerminalState::Failed {
                    observation: Observation::blank().with_mutation_evidence(
                        MutationEvidence::new(
                            vec![mutant("caught", 2)],
                            vec![mutant("unviable", 3)],
                        ),
                    ),
                    failure: TaskFailure::MutationFailures {
                        findings: Box::new(MutationFailures::new(finding, Vec::new())),
                    },
                });

                let events = run.events().expect("the mutation failure must compose");
                let task = events.first().expect("the mutation task event must exist");
                let summary = events
                    .last()
                    .expect("the mutation summary event must exist");
                let evidence = field(task, "mutation_evidence");
                let rendered_failure = field(task, "failure");
                let tasks = field(summary, "tasks");
                let failure: serde_json::Value =
                    serde_json::from_str(&rendered_failure).expect("the failure object must parse");

                assert_eq!(
                    tasks,
                    format!(
                        "[{{\"failure_class\":\"verification\",\"mutation_evidence\":\
                     {evidence},\"state\":\"failed\",\
                     \"task_id\":\"model::double#mutation-unit\",\
                     \"task_kind\":\"mutation-unit\"}}]"
                    )
                );
                assert_eq!(
                    failure
                        .pointer("/checked")
                        .and_then(serde_json::Value::as_str),
                    Some("every planned mutant satisfied the task-class policy")
                );
                assert_eq!(
                    failure
                        .pointer("/found")
                        .and_then(serde_json::Value::as_str),
                    Some("1 planned mutants violated the task-class policy")
                );
                assert_eq!(
                    failure
                        .pointer("/target")
                        .and_then(serde_json::Value::as_str),
                    Some("model::double")
                );
                assert_eq!(
                    failure
                        .pointer("/task_kind")
                        .and_then(serde_json::Value::as_str),
                    Some("mutation-unit")
                );
                assert_eq!(
                    failure
                        .pointer("/command/state")
                        .and_then(serde_json::Value::as_str),
                    Some("not-observed")
                );
                assert_eq!(
                    failure
                        .pointer("/items/0/kind")
                        .and_then(serde_json::Value::as_str),
                    Some("surviving")
                );
                assert_eq!(
                    failure
                        .pointer("/items/0/candidate/name")
                        .and_then(serde_json::Value::as_str),
                    Some("survivor")
                );
                assert!(failure.pointer("/tools/0/version").is_some());
                assert!(failure.pointer("/remedy").is_some());
            }

            pub(in crate::evidence) fn exercise_mutation_evidence_variants() {
                propagates_a_task_claim_composition_refusal();
                mutation_verdict_evidence_is_identical_in_task_and_summary();
                mutation_failure_retains_gating_and_non_gating_evidence();
            }

            #[test]
            fn public_events_exercise_every_private_planless_failure_shape() {
                super::super::render::exercise_planless_failure_variants();
            }

            #[test]
            fn mutation_refusal_omits_evidence() {
                let run = mutation_run_with(TerminalState::Failed {
                    observation: Observation::blank(),
                    failure: TaskFailure::RunnerFailure {
                        class: FailureClass::Tooling,
                        detail: Diagnostic::bounded("cargo-mutants could not start"),
                    },
                });

                let events = run.events().expect("the mutation refusal must compose");
                let task = events.first().expect("the mutation task event must exist");
                let summary = events
                    .last()
                    .expect("the mutation summary event must exist");
                let key = Key::parse("mutation_evidence").expect("the evidence key must parse");
                let observed = (task.object().get(&key), field(summary, "tasks"));

                assert_eq!(
                    observed,
                    (
                        None,
                        "[{\"failure_class\":\"tooling\",\"state\":\"failed\",\
                     \"task_id\":\"model::double#mutation-unit\",\
                     \"task_kind\":\"mutation-unit\"}]"
                            .to_owned(),
                    )
                );
            }

            #[test]
            fn withheld_mutation_task_omits_evidence() {
                let run = mutation_run_with(TerminalState::Withheld {
                    reason: Withheld::Unstarted,
                });

                let events = run.events().expect("the withheld mutation must compose");
                let task = events.first().expect("the mutation task event must exist");
                let summary = events
                    .last()
                    .expect("the mutation summary event must exist");
                let key = Key::parse("mutation_evidence").expect("the evidence key must parse");
                let observed = (task.object().get(&key), field(summary, "tasks"));

                assert_eq!(
                    observed,
                    (
                        None,
                        "[{\"state\":\"unstarted\",\"task_id\":\
                     \"model::double#mutation-unit\",\"task_kind\":\"mutation-unit\"}]"
                            .to_owned(),
                    )
                );
            }

            #[test]
            fn nonmutation_events_omit_mutation_evidence() {
                let default_events = run("HEAD", 'a', &["double"])
                    .events()
                    .expect("the default evidence must compose");
                let coverage_events = coverage_pass()
                    .events()
                    .expect("the coverage evidence must compose");
                let key = Key::parse("mutation_evidence").expect("the evidence key must parse");

                let observed = [
                    default_events.first().expect("the default task must exist"),
                    default_events
                        .last()
                        .expect("the default summary must exist"),
                    coverage_events
                        .first()
                        .expect("the coverage task must exist"),
                    coverage_events
                        .last()
                        .expect("the coverage summary must exist"),
                ]
                .map(|event| event.object().get(&key));

                assert_eq!(observed, [None, None, None, None]);
            }

            #[test]
            fn a_coverage_failure_retains_each_item_and_its_task_provenance() {
                let events = coverage_failure()
                    .events()
                    .expect("the fixture evidence must compose");
                let event = events.first().expect("the task event must exist");

                let observed = [
                    "target",
                    "task_kind",
                    "target_detail",
                    "contracts",
                    "tools",
                    "coverage_claim",
                ]
                .map(|name| field(event, name));

                assert_eq!(
                    observed,
                    [
                        "\"model::double\"".to_owned(),
                        "\"coverage-unit\"".to_owned(),
                        "{\"cargo_target\":\"rust-test-isolator\",\"file\":\"src/lib.rs\",\
                     \"function_kind\":\"free-function\",\"module_path\":\"model\",\
                     \"name\":\"double\",\"owner\":{\"kind\":\"free\"},\
                     \"package\":\"rust-test-isolator\",\"span_end\":32,\"span_start\":0,\
                     \"target_kind\":\"lib\",\"visibility\":\"public\"}"
                            .to_owned(),
                        "[{\"class\":\"unit\",\"prefix\":\"model::tests::double\",\
                     \"test_count\":1}]"
                            .to_owned(),
                        coverage_tools(),
                        CLAIM_JSON.to_owned(),
                    ],
                    "one self-contained event must bind exact findings to their function and class"
                );
                let failure: serde_json::Value =
                    serde_json::from_str(&field(event, "failure")).expect("the failure must parse");
                assert_eq!(
                    failure
                        .pointer("/checked")
                        .and_then(serde_json::Value::as_str),
                    Some("every required target coverage item executed")
                );
                assert_eq!(
                    failure
                        .pointer("/found")
                        .and_then(serde_json::Value::as_str),
                    Some("2 required coverage items were uncovered")
                );
                assert_eq!(
                    failure
                        .pointer("/target")
                        .and_then(serde_json::Value::as_str),
                    Some("model::double")
                );
                assert_eq!(
                    failure
                        .pointer("/task_kind")
                        .and_then(serde_json::Value::as_str),
                    Some("coverage-unit")
                );
                assert_eq!(
                    failure
                        .pointer("/command/state")
                        .and_then(serde_json::Value::as_str),
                    Some("not-observed")
                );
                assert_eq!(
                    failure
                        .pointer("/count")
                        .and_then(serde_json::Value::as_u64),
                    Some(2)
                );
                assert_eq!(
                    failure
                        .pointer("/items/1/dimension/side")
                        .and_then(serde_json::Value::as_str),
                    Some("not-taken")
                );
                assert_eq!(
                    failure.pointer("/tools"),
                    Some(
                        &serde_json::from_str(&coverage_tools())
                            .expect("the exact tool evidence must parse")
                    )
                );
                assert!(failure.pointer("/remedy").is_some());
            }

            #[test]
            fn mutation_failure_evidence_retains_all_exact_kinds_in_order() {
                let expected = [
                    ("survivor", 2, MutationFailureKind::Surviving),
                    ("timeout", 3, MutationFailureKind::TimedOut),
                    ("missing", 4, MutationFailureKind::Unaccounted),
                ];
                let items = expected.map(|(name, line, kind)| MutationFailure {
                    candidate: mutant(name, line),
                    kind,
                });
                let [first, second, third] = items;
                let failure = TaskFailure::MutationFailures {
                    findings: Box::new(MutationFailures::new(first, vec![second, third])),
                };

                let rendered = failed(&failure).render();
                let document: serde_json::Value =
                    serde_json::from_str(&rendered).expect("the evidence must parse");

                assert_eq!(
                    document
                        .pointer("/count")
                        .and_then(serde_json::Value::as_u64),
                    Some(3)
                );
                for (index, (name, line, kind)) in expected.into_iter().enumerate() {
                    let field = |suffix: &str| format!("/items/{index}/{suffix}");
                    let text = |suffix: &str| {
                        document
                            .pointer(&field(suffix))
                            .and_then(serde_json::Value::as_str)
                    };
                    assert_eq!(text("kind"), Some(kind.name()));
                    assert_eq!(text("candidate/name"), Some(name));
                    assert_eq!(text("candidate/package"), Some("alpha"));
                    assert_eq!(text("candidate/file"), Some("alpha/src/lib.rs"));
                    assert_eq!(text("candidate/function"), Some("double"));
                    assert_eq!(text("candidate/replacement"), Some("0"));
                    assert_eq!(text("candidate/return_type"), Some("-> u64"));
                    assert_eq!(
                        document
                            .pointer(&field("candidate/mutation_span/start/line"))
                            .and_then(serde_json::Value::as_u64),
                        Some(line)
                    );
                }
            }

            #[test]
            fn a_passing_coverage_task_and_summary_retain_the_same_claim() {
                let events = coverage_pass()
                    .events()
                    .expect("the fixture evidence must compose");
                let task = events.first().expect("the task event must exist");
                let summary = events.last().expect("the summary event must exist");

                assert_eq!(field(task, "coverage_claim"), CLAIM_JSON);
                assert_eq!(
                    field(summary, "tasks"),
                    "[{\"coverage_claim\":{\"boundary\":\
                 \"task-target-owned-source-span\",\"generated_function_count\":2,\
                 \"kind\":\"source-level-union\"},\"state\":\"passed\",\
                 \"task_id\":\"model::double#coverage-unit\",\
                 \"task_kind\":\"coverage-unit\"}]"
                );
            }

            #[test]
            fn every_event_retains_the_exact_coverage_probe_identity() {
                let events = coverage_failure()
                    .events()
                    .expect("the fixture evidence must compose");
                let expected = coverage_tools();

                assert!(events.iter().all(|event| field(event, "tools") == expected));
            }

            #[test]
            fn the_summary_retains_each_actual_failure_class() {
                let events = coverage_failure()
                    .events()
                    .expect("the fixture evidence must compose");
                let summary = events.last().expect("the summary event must exist");

                assert_eq!(
                    field(summary, "tasks"),
                    "[{\"coverage_claim\":{\"boundary\":\"task-target-owned-source-span\",\
                 \"generated_function_count\":2,\"kind\":\"source-level-union\"},\
                 \"failure_class\":\"verification\",\"state\":\"failed\",\
                 \"task_id\":\"model::double#coverage-unit\",\
                 \"task_kind\":\"coverage-unit\"}]"
                );
            }
        }

        /// The `Run::render` contract.
        mod render {
            use crate::evidence::SchemaVersion;
            use crate::model::contract::TestClass;

            #[test]
            fn preserves_legacy_generic_owner_identity_and_order() {
                super::super::assert_legacy_generic_order();
                super::super::assert_every_owner_shape_renders("process::Error");
                super::super::assert_every_task_scope_renders();
                super::super::assert_composed_event_refusals_propagate();
            }

            #[test]
            fn refuses_a_document_with_colliding_legacy_task_identities() {
                let run = super::super::legacy_owner_collision(
                    SchemaVersion::V10,
                    "process::Error",
                    "selection::Error",
                );

                let _error = run
                    .render()
                    .expect_err("the lossy legacy document must refuse");
            }

            #[test]
            fn refuses_each_run_wide_legacy_contract_prefix_widening() {
                for schema_version in super::super::LEGACY_SCHEMAS {
                    for (shape, class) in super::super::LEGACY_SCOPE_CASES {
                        for reverse_current_order in [false, true] {
                            let run = super::super::legacy_prefix_relation_run_for_scope(
                                schema_version,
                                shape,
                                class,
                                super::super::LegacyPrefixRelation::Widening,
                                reverse_current_order,
                            );

                            super::super::final_legacy_prefix_widening_assertion(
                                &run,
                                schema_version,
                                class,
                                super::super::LegacyEvidenceEntrypoint::Render,
                                reverse_current_order,
                            );
                        }
                    }
                }
            }

            #[test]
            fn refuses_a_widening_with_an_interposed_projected_sibling() {
                for schema_version in super::super::LEGACY_SCHEMAS {
                    for class in [TestClass::Unit, TestClass::Property] {
                        for reverse_current_order in [false, true] {
                            let run = super::super::legacy_interposed_prefix_widening_run(
                                schema_version,
                                class,
                                reverse_current_order,
                            );

                            super::super::final_interposed_legacy_prefix_widening_assertion(
                                &run,
                                schema_version,
                                class,
                                super::super::LegacyEvidenceEntrypoint::Render,
                                reverse_current_order,
                            );
                        }
                    }
                }
                for class in [TestClass::Unit, TestClass::Property] {
                    for reverse_current_order in [false, true] {
                        super::super::assert_interposed_v11_exactness(
                            super::super::LegacyEvidenceEntrypoint::Render,
                            class,
                            reverse_current_order,
                        );
                    }
                }
            }

            #[test]
            fn preserves_legacy_prefix_controls_and_v11_exactness() {
                for class in [TestClass::Unit, TestClass::Property] {
                    for reverse_current_order in [false, true] {
                        super::super::assert_legacy_prefix_controls(
                            super::super::LegacyEvidenceEntrypoint::Render,
                            class,
                            reverse_current_order,
                        );
                    }
                }
            }

            #[test]
            fn retains_both_distinct_tasks_in_the_current_schema() {
                let run = super::super::legacy_owner_collision(
                    SchemaVersion::V11,
                    "process::Error",
                    "selection::Error",
                );

                let rendered = run
                    .render()
                    .expect("the current schema must retain both task identities");
                let events = rendered
                    .lines()
                    .map(|line| {
                        serde_json::from_str::<serde_json::Value>(line)
                            .expect("every evidence event must parse")
                    })
                    .collect::<Vec<_>>();
                let expected_ids = [
                    "model::alpha#test",
                    "model::<From<process::Error> for Error>::from#test",
                    "model::<From<selection::Error> for Error>::from#test",
                ];
                let observed_events = events
                    .iter()
                    .take(3)
                    .map(|event| event["task_id"].as_str())
                    .collect::<Vec<_>>();
                let summary = events.last().expect("the summary event must exist");
                let summary_ids = summary["tasks"]
                    .as_array()
                    .expect("the summary task array must exist")
                    .iter()
                    .map(|task| task["task_id"].as_str())
                    .collect::<Vec<_>>();
                let summary_states = summary["tasks"]
                    .as_array()
                    .expect("the summary task array must exist")
                    .iter()
                    .map(|task| task["state"].as_str())
                    .collect::<Vec<_>>();

                assert_eq!(events.len(), 4);
                assert_eq!(observed_events, expected_ids.map(Some));
                assert_eq!(summary_ids, expected_ids.map(Some));
                assert_eq!(
                    summary_states,
                    [Some("passed"), Some("passed"), Some("refused")]
                );
                assert!(!rendered.contains("<From for Error>"));
            }
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::inline_modules,
    reason = "property contracts stay inline with the production function they verify"
)]
mod proptests {
    #[expect(
        clippy::expect_used,
        reason = "generated closed phase states must compose valid task evidence"
    )]
    mod workflow_tasks {
        use crate::evidence::tests::combined_document::phase_with_state;
        use crate::evidence::workflow_tasks;
        use crate::failure::FailureClass;
        use crate::model::task::{
            CoverageClaim, Diagnostic, MutationApplicability, Observation, TerminalState,
        };
        use core::num::NonZeroUsize;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn retains_generated_phase_and_state(mutation in any::<bool>(), refused in any::<bool>()) {
                let state = if refused {
                    TerminalState::Refused {
                        class: FailureClass::Verification,
                        detail: Diagnostic::bounded("generated task refused"),
                    }
                } else if mutation {
                    TerminalState::NotApplicable {
                        reason: MutationApplicability::NoGeneratedMutants,
                    }
                } else {
                    TerminalState::Passed {
                        observation: Observation::blank().with_coverage_claim(
                            CoverageClaim::source_level_union(NonZeroUsize::MIN),
                        ),
                    }
                };
                let run = phase_with_state(mutation, state);
                let tasks = workflow_tasks(&run);
                let task: serde_json::Value = serde_json::from_str(
                    &tasks.first().expect("one generated task must exist").render(),
                ).expect("the generated task entry must parse");

                prop_assert_eq!(tasks.len(), 1);
                prop_assert_eq!(
                    task.pointer("/phase").and_then(serde_json::Value::as_str),
                    Some(if mutation { "mutation" } else { "coverage" }),
                );
                prop_assert_eq!(
                    task.pointer("/task_kind").and_then(serde_json::Value::as_str),
                    Some(if mutation { "mutation-unit" } else { "coverage-unit" }),
                );
                prop_assert_eq!(
                    task.pointer("/state").and_then(serde_json::Value::as_str),
                    Some(if refused { "refused" } else if mutation { "not_applicable" } else { "passed" }),
                );
            }
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "generated closed workflow states must compose valid evidence"
    )]
    mod combined_document {
        use crate::cli::Mode;
        use crate::evidence::tests::combined_document::{phase_with_argument, phase_with_state};
        use crate::evidence::{
            CombinedMutationRefusal, Error, Run, RunSelection, SchemaVersion, combined_document,
        };
        use crate::failure::FailureClass;
        use crate::model::selector::Selector;
        use crate::model::task::{
            CoverageClaim, Diagnostic, MutationApplicability, Observation, RunSummary,
            TerminalState,
        };
        use core::num::NonZeroUsize;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn preserves_generated_phase_render_refusals(legacy_coverage in any::<bool>()) {
                let phase = |mode| {
                    Run::selected(
                        RunSelection::AllFunctions {
                            selected: Vec::new(),
                            excluded: Vec::new(),
                        },
                        super::super::tests::options(),
                        RunSummary::from_outcomes(
                            super::super::tests::snapshot('a'),
                            mode,
                            Vec::new(),
                        ).expect("the generated empty phase must compose"),
                    )
                };
                let legacy = |mode| phase(mode).with_schema_version_for_test(SchemaVersion::V12);
                let result = if legacy_coverage {
                    combined_document(&legacy(Mode::Coverage), None, Some("coverage_failed"), None)
                } else {
                    combined_document(&phase(Mode::Coverage), Some(&legacy(Mode::Mutation)), None, None)
                };

                prop_assert_eq!(
                    result,
                    Err(Error::LegacyAllFunctions { schema_version: SchemaVersion::V12 }),
                );
            }

            #[test]
            fn marks_exactly_two_generated_empty_phases_as_empty_selection(
                coverage_empty in any::<bool>(),
                mutation_empty in any::<bool>(),
            ) {
                let coverage = if coverage_empty {
                    Run::selected(
                        RunSelection::change(Selector::parse("HEAD").expect("the selector must parse")),
                        super::super::tests::options(),
                        RunSummary::from_outcomes(
                            super::super::tests::snapshot('a'),
                            Mode::Coverage,
                            Vec::new(),
                        ).expect("the generated empty coverage phase must compose"),
                    )
                } else {
                    phase_with_state(false, TerminalState::Passed {
                        observation: Observation::blank().with_coverage_claim(
                            CoverageClaim::source_level_union(NonZeroUsize::MIN),
                        ),
                    })
                };
                let mutation = if mutation_empty {
                    Run::selected(
                        RunSelection::change(Selector::parse("HEAD").expect("the selector must parse")),
                        super::super::tests::options(),
                        RunSummary::from_outcomes(super::super::tests::snapshot('a'), Mode::Mutation, Vec::new())
                            .expect("the generated empty mutation phase must compose"),
                    )
                } else {
                    phase_with_state(true, TerminalState::NotApplicable {
                        reason: MutationApplicability::NoGeneratedMutants,
                    })
                };
                let document = combined_document(&coverage, Some(&mutation), None, None)
                    .expect("the mixed empty and non-applicable phases must compose");
                let summary: serde_json::Value = serde_json::from_str(
                    document.lines().last().expect("the workflow summary must exist"),
                ).expect("the workflow summary must parse");

                prop_assert_eq!(
                    summary.pointer("/verdict").and_then(serde_json::Value::as_str),
                    Some(if coverage_empty && mutation_empty { "empty_selection" } else { "passed" }),
                );
            }

            #[test]
            fn preserves_generated_completed_phase_verdicts(
                coverage_fails in any::<bool>(),
                mutation_fails in any::<bool>(),
                borrowed in any::<bool>(),
            ) {
                let coverage_state = if coverage_fails {
                    TerminalState::Refused {
                        class: FailureClass::Verification,
                        detail: Diagnostic::bounded("generated coverage refusal"),
                    }
                } else {
                    TerminalState::Passed {
                        observation: Observation::blank().with_coverage_claim(
                            CoverageClaim::source_level_union(NonZeroUsize::MIN),
                        ),
                    }
                };
                let mutation_state = if mutation_fails {
                    TerminalState::Refused {
                        class: FailureClass::Verification,
                        detail: Diagnostic::bounded("generated mutation refusal"),
                    }
                } else {
                    TerminalState::NotApplicable {
                        reason: MutationApplicability::NoGeneratedMutants,
                    }
                };
                let argument = borrowed.then_some("&'static Input");
                let coverage = phase_with_argument(false, coverage_state, argument);
                let mutation = phase_with_argument(true, mutation_state, argument);
                let document = combined_document(
                    &coverage,
                    Some(&mutation),
                    None,
                    None,
                ).expect("generated completed phases must compose");
                let events = document.lines().map(|line| {
                    serde_json::from_str::<serde_json::Value>(line)
                        .expect("the generated event must parse")
                }).collect::<Vec<_>>();
                let summary = events.last().expect("the workflow summary must exist");

                prop_assert_eq!(
                    summary.pointer("/verdict").and_then(serde_json::Value::as_str),
                    Some(if coverage_fails || mutation_fails { "failed" } else { "passed" }),
                );
                prop_assert_eq!(events.len(), 5);
                prop_assert_eq!(summary.pointer("/schema_version").and_then(serde_json::Value::as_u64),
                    Some(if borrowed { 15 } else { 14 }));
            }

            #[test]
            fn preserves_generated_skipped_mutation_refusals(
                drift in any::<bool>(),
                refusal_event in any::<bool>(),
                borrowed in any::<bool>(),
            ) {
                let coverage = phase_with_argument(false, TerminalState::Passed {
                    observation: Observation::blank().with_coverage_claim(
                        CoverageClaim::source_level_union(NonZeroUsize::MIN),
                    ),
                }, borrowed.then_some("&mut Input"));
                let reason = if drift { "input_drift" } else { "coverage_failed" };
                let refusal = CombinedMutationRefusal::new(
                    refusal_event.then_some("{\"event\":\"invocation_failure\"}\n"),
                    FailureClass::Tooling,
                    "generated mutation setup refusal",
                );
                let document = combined_document(&coverage, None, Some(reason), Some(&refusal))
                    .expect("a generated skipped phase must compose");
                let events = document.lines().map(|line| {
                    serde_json::from_str::<serde_json::Value>(line)
                        .expect("the generated event must parse")
                }).collect::<Vec<_>>();
                let summary = events.last().expect("the workflow summary must exist");

                prop_assert_eq!(events.len(), if refusal_event { 4 } else { 3 });
                prop_assert_eq!(summary.pointer("/schema_version").and_then(serde_json::Value::as_u64),
                    Some(if borrowed { 15 } else { 14 }));
                prop_assert_eq!(
                    summary.pointer("/phases/1/reason").and_then(serde_json::Value::as_str),
                    Some(reason),
                );
            }

            #[test]
            fn keeps_generated_mutation_state_after_coverage(mutation_runs in any::<bool>(), drift in any::<bool>()) {
                let selection = RunSelection::change(
                    Selector::parse("HEAD").expect("the selector must parse"),
                );
                let phase = |mode| {
                    Run::selected(
                        selection.clone(),
                        super::super::tests::options(),
                        RunSummary::from_outcomes(
                            super::super::tests::snapshot('a'),
                            mode,
                            Vec::new(),
                        )
                        .expect("the empty phase must compose"),
                    )
                };
                let coverage = phase(Mode::Coverage);
                let mutation = mutation_runs.then(|| phase(Mode::Mutation));
                let reason = if mutation_runs {
                    None
                } else if drift {
                    Some("input_drift")
                } else {
                    Some("coverage_failed")
                };
                let document = combined_document(&coverage, mutation.as_ref(), reason, None)
                    .expect("each closed phase state must compose");
                let mut events = document.lines().map(|line| {
                    serde_json::from_str::<serde_json::Value>(line)
                        .expect("each event must parse")
                });
                let coverage_event = events.next().expect("Coverage must be first");
                let second = events.next().expect("the workflow must end with a summary");
                let final_event = if mutation_runs {
                    events.next().expect("Mutation must precede the workflow summary")
                } else {
                    second.clone()
                };

                prop_assert!(events.next().is_none());
                prop_assert_eq!(
                    coverage_event.pointer("/mode").and_then(serde_json::Value::as_str),
                    Some("coverage")
                );
                prop_assert_eq!(
                    final_event.pointer("/event").and_then(serde_json::Value::as_str),
                    Some("workflow_summary")
                );
                if mutation_runs {
                    prop_assert_eq!(
                        second.pointer("/mode").and_then(serde_json::Value::as_str),
                        Some("mutation")
                    );
                    prop_assert_eq!(
                        final_event.pointer("/phases/1/state").and_then(serde_json::Value::as_str),
                        Some("completed")
                    );
                } else {
                    prop_assert_eq!(
                        final_event.pointer("/phases/1/state").and_then(serde_json::Value::as_str),
                        Some("skipped")
                    );
                    prop_assert_eq!(
                        final_event.pointer("/phases/1/reason").and_then(serde_json::Value::as_str),
                        reason
                    );
                }
            }
        }
    }

    mod combined_mutation_refusal {
        mod new {
            use crate::evidence::CombinedMutationRefusal;
            use crate::failure::FailureClass;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_generated_refusal_details(detail in ".{0,48}", has_event in any::<bool>(), tooling in any::<bool>()) {
                    let event = has_event.then_some("{\"event\":\"invocation_failure\"}\n");
                    let class = if tooling {
                        FailureClass::Tooling
                    } else {
                        FailureClass::Verification
                    };
                    let refusal = CombinedMutationRefusal::new(event, class, &detail);

                    prop_assert_eq!(refusal.event, event);
                    prop_assert_eq!(refusal.class, class);
                    prop_assert_eq!(refusal.detail, detail.as_str());
                }
            }
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "the generated accessor witnesses require one valid checked collision"
    )]
    mod legacy_task_identity_collision {
        use crate::evidence::{Error, LegacyTaskIdentityCollision, SchemaVersion};
        use proptest::prelude::*;

        fn assert_repeated_task_is_refused(argument: &str) {
            let repeated = super::super::tests::generic_trait_task(argument);
            assert_eq!(
                LegacyTaskIdentityCollision::new(SchemaVersion::V10, &repeated, &repeated,),
                None
            );
        }

        fn collision(first: &str, second: &str) -> Result<LegacyTaskIdentityCollision, Error> {
            assert_repeated_task_is_refused(first);
            let error =
                super::super::tests::legacy_owner_collision(SchemaVersion::V10, first, second)
                    .events()
                    .expect_err("the generated lossy legacy projection must refuse");
            match error {
                Error::LegacyTaskIdentityCollision { collision } => Ok(collision),
                other @ (Error::Json { .. }
                | Error::LegacyExtendedOwner { .. }
                | Error::LegacyAllFunctions { .. }
                | Error::LegacyBinaryEntrypoint { .. }
                | Error::UnsupportedSchemaVersion { .. }
                | Error::IntegerOutOfRange { .. }
                | Error::ArtifactPath { .. }
                | Error::LegacyContractPrefixWidening { .. }) => Err(other),
            }
        }

        mod schema_version {
            use super::*;

            proptest! {
                #[test]
                fn exposes_the_checked_legacy_schema_for_every_distinct_pair(
                    first in "[a-z][a-z0-9_]{0,7}::Error",
                    second in "[a-z][a-z0-9_]{0,7}::Error",
                ) {
                    prop_assume!(first != second);
                    prop_assert_eq!(
                        super::collision(&first, &second)
                            .expect("the generated fixture must produce a collision")
                            .schema_version(),
                        SchemaVersion::V10
                    );
                }
            }
        }

        mod first {
            use super::*;

            proptest! {
                #[test]
                fn exposes_every_first_distinct_current_identity(
                    first in "[a-z][a-z0-9_]{0,7}::Error",
                    second in "[a-z][a-z0-9_]{0,7}::Error",
                ) {
                    prop_assume!(first != second);
                    let expected = [
                        format!("model::<From<{first}> for Error>::from#test"),
                        format!("model::<From<{second}> for Error>::from#test"),
                    ];
                    let collision = super::collision(&first, &second)
                        .expect("the generated fixture must produce a collision");
                    prop_assert!(collision.first() < collision.second());
                    prop_assert!(expected.contains(&collision.first().to_string()));
                }
            }
        }

        mod second {
            use super::*;

            proptest! {
                #[test]
                fn exposes_every_second_distinct_current_identity(
                    first in "[a-z][a-z0-9_]{0,7}::Error",
                    second in "[a-z][a-z0-9_]{0,7}::Error",
                ) {
                    prop_assume!(first != second);
                    let expected = [
                        format!("model::<From<{first}> for Error>::from#test"),
                        format!("model::<From<{second}> for Error>::from#test"),
                    ];
                    let collision = super::collision(&first, &second)
                        .expect("the generated fixture must produce a collision");
                    prop_assert!(collision.first() < collision.second());
                    prop_assert!(expected.contains(&collision.second().to_string()));
                }
            }
        }

        mod projected {
            use super::*;

            proptest! {
                #[test]
                fn exposes_the_shared_projection_for_every_distinct_pair(
                    first in "[a-z][a-z0-9_]{0,7}::Error",
                    second in "[a-z][a-z0-9_]{0,7}::Error",
                ) {
                    prop_assume!(first != second);
                    prop_assert_eq!(
                        super::collision(&first, &second)
                            .expect("the generated fixture must produce a collision")
                            .projected()
                            .to_string(),
                        "model::<From for Error>::from#test"
                    );
                }
            }
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "the generated boundary witness must construct every closed evidence state"
    )]
    mod event {
        use crate::cli::Mode;
        use crate::evidence::{
            ArtifactRequestPresentation, GitInvocationPresentation, InvocationFailure,
            ListingKindPresentation, PlanlessCancellationCause, PlanlessChildStage,
            PlanlessFailure, PlanlessGitStage, PlanlessStage,
        };
        use crate::failure::FailureClass;
        use crate::model::repository::AbsolutePath;
        use crate::model::task::{JobLimit, Observation};
        use crate::process::{ChildRequest, ChildResult, Completion, StdoutCapture};
        use core::num::{NonZeroU64, NonZeroUsize};
        use proptest::prelude::*;
        use std::path::PathBuf;

        /// One exact child request for generated presentation states.
        fn child_request() -> ChildRequest {
            ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec!["--version".to_owned()],
                directory: PathBuf::from("/repo"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Structured,
            }
        }

        /// One completed child result for every post-start state.
        fn child_result() -> ChildResult {
            ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            }
        }

        /// One presentation-only artifact request at the named output.
        fn artifact(output: &str) -> ArtifactRequestPresentation {
            ArtifactRequestPresentation::new(
                child_request(),
                AbsolutePath::parse(output).expect("the generated fixture path must parse"),
                NonZeroU64::MIN,
            )
        }

        /// Renders one failure through the public taskless evidence boundary.
        fn rendered(failure: PlanlessFailure) -> String {
            InvocationFailure::for_test(
                "HEAD",
                Mode::Mutation,
                JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                false,
                false,
                failure,
                Vec::new(),
            )
            .render()
            .expect("every generated presentation must compose")
        }

        proptest! {
            #[test]
            fn renders_every_closed_pre_plan_state(detail in "[a-z]{1,24}") {
                let detail_fragment = format!("\"detail\":\"{detail}\"");
                let stages = [
                    PlanlessStage::Selector,
                    PlanlessStage::Preflight,
                    PlanlessStage::Resolve,
                    PlanlessStage::Discovery,
                    PlanlessStage::Metadata,
                    PlanlessStage::Probe,
                    PlanlessStage::ContractMapping,
                    PlanlessStage::Planning,
                    PlanlessStage::MutationListing,
                ];
                for stage in stages {
                    let evidence = rendered(PlanlessFailure::refusal(
                        stage,
                        FailureClass::Contract,
                        &detail,
                    ));
                    prop_assert!(evidence.contains(&detail_fragment));
                }

                let failures = vec![
                    PlanlessFailure::child_refusal(
                        PlanlessChildStage::Metadata,
                        child_request(),
                        FailureClass::Tooling,
                        &detail,
                        child_result(),
                    ),
                    PlanlessFailure::child_before_start(
                        PlanlessChildStage::Metadata,
                        child_request(),
                        PlanlessCancellationCause::FailFast,
                        FailureClass::Tooling,
                        &detail,
                        Vec::new(),
                    ),
                    PlanlessFailure::child_started(
                        PlanlessChildStage::Probe,
                        child_request(),
                        PlanlessCancellationCause::Interrupt,
                        FailureClass::Tooling,
                        &detail,
                        child_result(),
                        Vec::new(),
                    ),
                    PlanlessFailure::git_boundary_before_start(
                        PlanlessGitStage::Preflight,
                        GitInvocationPresentation::Repository {
                            arguments: vec!["rev-parse".to_owned()],
                        },
                        PlanlessCancellationCause::Poisoned,
                        FailureClass::Tooling,
                        &detail,
                    ),
                    PlanlessFailure::git_process_before_start(
                        PlanlessGitStage::Resolve,
                        GitInvocationPresentation::Indexed {
                            index_file: PathBuf::from("/owned/index"),
                            arguments: vec!["write-tree".to_owned()],
                        },
                        PlanlessCancellationCause::FailFast,
                        FailureClass::Tooling,
                        &detail,
                        artifact("/owned/git-before"),
                        1,
                    ),
                    PlanlessFailure::git_process_started(
                        PlanlessGitStage::Discovery,
                        GitInvocationPresentation::Repository {
                            arguments: vec!["cat-file".to_owned()],
                        },
                        PlanlessCancellationCause::Interrupt,
                        FailureClass::Tooling,
                        &detail,
                        artifact("/owned/git-started"),
                        child_result(),
                        1,
                        2,
                    ),
                    PlanlessFailure::listing_before_start(
                        ListingKindPresentation::Initial,
                        artifact("/owned/list-initial"),
                        PlanlessCancellationCause::FailFast,
                        FailureClass::Tooling,
                        &detail,
                        1,
                    ),
                    PlanlessFailure::listing_started(
                        ListingKindPresentation::Global,
                        artifact("/owned/list-global"),
                        PlanlessCancellationCause::Interrupt,
                        FailureClass::Tooling,
                        &detail,
                        child_result(),
                        1,
                        2,
                    ),
                    PlanlessFailure::listing_started(
                        ListingKindPresentation::Target { index: 3 },
                        artifact("/owned/list-target"),
                        PlanlessCancellationCause::Poisoned,
                        FailureClass::Tooling,
                        &detail,
                        child_result(),
                        1,
                        2,
                    ),
                ];
                for failure in failures {
                    prop_assert!(rendered(failure).contains(&detail_fragment));
                }
            }
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "generated taskless evidence uses fixed values that must remain valid"
    )]
    mod invocation_failure {
        use crate::cli::Mode;
        use crate::evidence::{
            Error, InvocationFailure, PlanlessFailure, PlanlessStage, SchemaVersion,
        };
        use crate::failure::FailureClass;
        use crate::model::task::JobLimit;
        use core::num::NonZeroUsize;
        use proptest::prelude::*;

        fn failure(all_functions: bool, detail: &str) -> InvocationFailure {
            InvocationFailure::new_selection(
                None,
                &[],
                all_functions,
                Mode::Test,
                JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                false,
                false,
                PlanlessFailure::refusal(PlanlessStage::Discovery, FailureClass::Contract, detail),
                Vec::new(),
            )
        }

        mod new_selection {
            use super::*;

            proptest! {
                #[test]
                fn retains_each_generated_exhaustive_flag(all_functions in any::<bool>()) {
                    let evidence = super::failure(all_functions, "inventory refused");

                    prop_assert_eq!(evidence.all_functions, all_functions);
                    prop_assert!(evidence.selector.is_none());
                    prop_assert!(evidence.functions.is_empty());
                }
            }
        }

        mod new_workflow_selection {
            use super::*;
            use crate::cli::Workflow;
            use core::slice;

            proptest! {
                #[test]
                fn extended_queries_select_v15_for_every_workflow(
                    lifetime in "life[a-z]{1,8}",
                    mutable in any::<bool>(),
                ) {
                    let qualifier = if mutable { "mut " } else { "" };
                    let borrowed = format!("<From<&'{lifetime} {qualifier}Input> for Error>::from");
                    let lifetime_only = format!("<Borrow<'{lifetime}> for Error>::borrow");
                    for workflow in [Workflow::Test, Workflow::Coverage, Workflow::Mutation, Workflow::CoverageMutation] {
                        for (query, extended) in [
                            (borrowed.as_str(), true), (lifetime_only.as_str(), true),
                            ("<From<Input> for Error>::from", false), ("from", false),
                            ("bad::<From<&Input> for Error>", false),
                        ] {
                            let owned_query = query.to_owned();
                            let evidence = InvocationFailure::new_workflow_selection(
                                Some("HEAD"), slice::from_ref(&owned_query), false, workflow,
                                JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                                false, false,
                                PlanlessFailure::refusal(PlanlessStage::Discovery, FailureClass::Contract, "query refused"),
                                Vec::new(),
                            );
                            let expected = if extended { SchemaVersion::V15 }
                                else if workflow == Workflow::CoverageMutation { SchemaVersion::V14 }
                                else { SchemaVersion::CURRENT };
                            prop_assert_eq!(evidence.schema_version, expected);
                            prop_assert_eq!(evidence.workflow, workflow);
                            prop_assert_eq!(evidence.functions, vec![owned_query]);
                        }
                    }
                }

                #[test]
                fn retains_generated_workflow_refusal_options(
                    workflow in prop_oneof![
                        Just(Workflow::Test),
                        Just(Workflow::Coverage),
                        Just(Workflow::Mutation),
                        Just(Workflow::CoverageMutation),
                    ],
                    all_functions in any::<bool>(),
                    fail_fast in any::<bool>(),
                    verbose in any::<bool>(),
                    detail in ".{0,32}",
                ) {
                    let selector = (!all_functions).then_some("HEAD");
                    let failure = InvocationFailure::new_workflow_selection(
                        selector,
                        &[],
                        all_functions,
                        workflow,
                        JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                        fail_fast,
                        verbose,
                        PlanlessFailure::refusal(
                            PlanlessStage::Preflight,
                            FailureClass::Tooling,
                            &detail,
                        ),
                        Vec::new(),
                    );
                    let event: serde_json::Value = serde_json::from_str(
                        &failure.event().expect("the generated refusal must compose").render()
                    ).expect("the event must parse");
                    let schema = if workflow == Workflow::CoverageMutation {
                        SchemaVersion::V14
                    } else {
                        SchemaVersion::CURRENT
                    };

                    prop_assert_eq!(failure.workflow, workflow);
                    prop_assert_eq!(failure.schema_version, schema);
                    prop_assert_eq!(failure.selector, selector.map(str::to_owned));
                    prop_assert_eq!(failure.all_functions, all_functions);
                    prop_assert_eq!(failure.fail_fast, fail_fast);
                    prop_assert_eq!(failure.verbose, verbose);
                    prop_assert_eq!(
                        event.get("schema_version").and_then(serde_json::Value::as_u64),
                        Some(schema.number())
                    );
                    if workflow == Workflow::CoverageMutation {
                        prop_assert_eq!(
                            event.get("workflow").and_then(serde_json::Value::as_str),
                            Some("coverage-mutation")
                        );
                        prop_assert!(event.get("mode").is_none());
                    } else {
                        prop_assert_eq!(
                            event.get("mode").and_then(serde_json::Value::as_str),
                            Some(workflow.name())
                        );
                        prop_assert!(event.get("workflow").is_none());
                    }
                }
            }
        }

        mod event {
            use super::*;
            use crate::cli::Workflow;
            use crate::model::repository::AbsolutePath;
            use proptest::collection::vec;

            proptest! {
                #[test]
                fn reference_queries_refuse_every_frozen_taskless_schema(
                    lifetime in "life[a-z]{1,8}",
                    mutable in any::<bool>(),
                ) {
                    let qualifier = if mutable { "mut " } else { "" };
                    let query = format!("<From<&'{lifetime} {qualifier}Input> for Error>::from");
                    let mut evidence = super::failure(false, "query refused");
                    evidence.functions = vec![query.clone()];
                    for number in SchemaVersion::V1.number()..SchemaVersion::V15.number() {
                        let schema_version = SchemaVersion::parse(&number.to_string()).expect("schema must parse");
                        prop_assert_eq!(evidence.clone().with_schema_version_for_test(schema_version).event(),
                            Err(Error::LegacyExtendedOwner { schema_version }));
                    }
                    let event = evidence.with_schema_version_for_test(SchemaVersion::V15).event()
                        .expect("V15 must preserve the query").render();
                    let value: serde_json::Value = serde_json::from_str(&event).expect("event must parse");
                    prop_assert_eq!(value.pointer("/selection/kind").and_then(serde_json::Value::as_str), Some("functions"));
                    prop_assert_eq!(value.pointer("/schema_version").and_then(serde_json::Value::as_u64), Some(15));
                    prop_assert_eq!(value.pointer("/selection/queries/0").and_then(serde_json::Value::as_str), Some(query.as_str()));
                }

                #[test]
                fn refuses_exhaustive_selection_in_each_generated_legacy_schema(
                    number in 1..SchemaVersion::V13.number(),
                ) {
                    let schema_version = SchemaVersion::parse(&number.to_string())
                        .expect("the generated legacy schema must parse");
                    let evidence = super::failure(true, "inventory refused")
                        .with_schema_version_for_test(schema_version);

                    prop_assert_eq!(
                        evidence.event(),
                        Err(Error::LegacyAllFunctions { schema_version }),
                    );
                }

                #[test]
                fn renders_each_generated_refusal_detail(detail in "[a-z]{1,24}") {
                    let rendered = super::failure(true, &detail)
                        .event()
                        .expect("the generated taskless event must compose")
                        .render();
                    let detail_field = format!("\"detail\":\"{detail}\"");

                    prop_assert!(rendered.contains(&detail_field));
                    prop_assert!(rendered.contains("\"kind\":\"all-functions\""));
                }

                #[test]
                fn preserves_generated_selection_and_workflow(
                    schema_number in 1..=SchemaVersion::V15.number(),
                    selector in any::<bool>(),
                    functions in vec("[a-z]{1,8}", 0..3),
                    all_functions in any::<bool>(),
                    combined in any::<bool>(),
                    artifact in "[a-z]{1,8}",
                ) {
                    let selector_text = selector.then_some("HEAD");
                    let workflow = if combined {
                        Workflow::CoverageMutation
                    } else {
                        Workflow::Test
                    };
                    let schema = SchemaVersion::parse(&schema_number.to_string())
                        .expect("the generated schema must parse");
                    let evidence = InvocationFailure::new_workflow_selection(
                        selector_text,
                        &functions,
                        all_functions,
                        workflow,
                        JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                        false,
                        false,
                        PlanlessFailure::refusal(
                            PlanlessStage::Discovery,
                            FailureClass::Contract,
                            "inventory refused",
                        ),
                        vec![AbsolutePath::parse(&format!("/tmp/{artifact}"))
                            .expect("the generated absolute path must parse")],
                    )
                    .with_schema_version_for_test(schema);

                    if schema < SchemaVersion::V13 && all_functions {
                        prop_assert_eq!(
                            evidence.event(),
                            Err(Error::LegacyAllFunctions { schema_version: schema }),
                        );
                        return Ok(());
                    }

                    let event: serde_json::Value = serde_json::from_str(
                        &evidence.event().expect("event must compose").render(),
                    )
                    .expect("event must parse");
                    if schema < SchemaVersion::V9 {
                        prop_assert_eq!(
                            event.get("selector").and_then(serde_json::Value::as_str),
                            Some(selector_text.unwrap_or_default())
                        );
                        prop_assert!(event.get("selection").is_none());
                    } else {
                        let selection = event.get("selection").expect("selection must exist");
                        let kind = if all_functions {
                            "all-functions"
                        } else {
                            match (selector, functions.is_empty()) {
                                (true, true) => "change",
                                (false, false) => "functions",
                                (true, false) => "changed-functions",
                                (false, true) => "missing",
                            }
                        };
                        prop_assert_eq!(
                            selection.get("kind").and_then(serde_json::Value::as_str),
                            Some(kind)
                        );
                        if all_functions && functions.is_empty() {
                            prop_assert!(selection.get("queries").is_none());
                        } else {
                            prop_assert_eq!(
                                selection.get("queries"),
                                Some(&serde_json::to_value(&functions).expect("queries must serialize"))
                            );
                        }
                        prop_assert_eq!(
                            selection.get("selector").and_then(serde_json::Value::as_str),
                            selector_text
                        );
                    }
                    if combined {
                        prop_assert_eq!(
                            event.get("workflow").and_then(serde_json::Value::as_str),
                            Some("coverage-mutation")
                        );
                        prop_assert!(event.get("mode").is_none());
                    } else {
                        prop_assert_eq!(
                            event.get("mode").and_then(serde_json::Value::as_str),
                            Some("test")
                        );
                        prop_assert!(event.get("workflow").is_none());
                    }
                    let retained = event.get("retained_artifacts")
                        .and_then(serde_json::Value::as_array)
                        .expect("retained paths must be an array");
                    let expected_path = format!("/tmp/{artifact}");
                    prop_assert_eq!(retained.len(), 1);
                    prop_assert_eq!(retained.first().and_then(serde_json::Value::as_str),
                        Some(expected_path.as_str()));
                }
            }
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "generated selection evidence uses one fixed valid selector"
    )]
    mod run_selection {
        mod name {
            use crate::evidence::RunSelection;
            use crate::model::selector::Selector;
            use proptest::prelude::*;

            const ALL_FUNCTIONS: u8 = 0;
            const CHANGE: u8 = 1;
            const FUNCTIONS: u8 = 2;
            const SHAPE_COUNT: u8 = 4;

            proptest! {
                #[test]
                fn names_each_generated_closed_shape(shape in ALL_FUNCTIONS..SHAPE_COUNT) {
                    let selection = match shape {
                        ALL_FUNCTIONS => RunSelection::AllFunctions {
                            selected: Vec::new(),
                            excluded: Vec::new(),
                        },
                        CHANGE => RunSelection::change(
                            Selector::parse("HEAD").expect("the selector must parse"),
                        ),
                        FUNCTIONS => RunSelection::Functions {
                            functions: Vec::new(),
                        },
                        _ => RunSelection::ChangedFunctions {
                            selector: Selector::parse("HEAD").expect("the selector must parse"),
                            functions: Vec::new(),
                        },
                    };
                    let expected = match shape {
                        ALL_FUNCTIONS => "all-functions",
                        CHANGE => "change",
                        FUNCTIONS => "functions",
                        _ => "changed-functions",
                    };

                    prop_assert_eq!(selection.name(), expected);
                }
            }
        }

        mod selector {
            use crate::evidence::RunSelection;
            use crate::model::selector::Selector;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn exposes_a_selector_exactly_when_generated(with_selector in any::<bool>()) {
                    let selection = if with_selector {
                        RunSelection::change(
                            Selector::parse("HEAD").expect("the selector must parse"),
                        )
                    } else {
                        RunSelection::AllFunctions {
                            selected: Vec::new(),
                            excluded: Vec::new(),
                        }
                    };

                    prop_assert_eq!(selection.selector().is_some(), with_selector);
                }
            }
        }

        mod function_count {
            use crate::evidence::RunSelection;
            use proptest::prelude::*;

            const MIN_SIZE: usize = 0;
            const MAX_SIZE: usize = 16;

            proptest! {
                #[test]
                fn counts_every_generated_exhaustive_selection(size in MIN_SIZE..MAX_SIZE) {
                    let selection = RunSelection::AllFunctions {
                        selected: vec![super::super::super::tests::target("value"); size],
                        excluded: Vec::new(),
                    };

                    prop_assert_eq!(selection.function_count(), size);
                }
            }
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "generated selection fixtures construct only valid exact identities"
    )]
    mod selection {
        use super::super::tests::{options, snapshot, target, task_with_owner};
        use crate::cli::Mode;
        use crate::discover::current::{FunctionDisposition, FunctionSelection};
        use crate::discover::targets::Discovery;
        use crate::evidence::{Run, RunSelection};
        use crate::model::function::{Owner, TargetFunction, TargetSet, TraitPath, TypePath};
        use crate::model::selection::FunctionQuery;
        use crate::model::selector::Selector;
        use crate::model::task::RunSummary;
        use proptest::prelude::*;

        const OWNER_FREE: u8 = 0;
        const OWNER_INHERENT: u8 = 1;
        const OWNER_VARIANTS: u8 = 3;

        /// One exact selection over one target and caller query.
        fn selection(
            query: &str,
            target: TargetFunction,
            disposition: FunctionDisposition,
        ) -> FunctionSelection {
            FunctionSelection::for_test(
                Discovery::from_current(
                    TargetSet::new(vec![target.clone()]).expect("one generated target must build"),
                    Vec::new(),
                ),
                vec![(
                    FunctionQuery::parse_query(query).expect("the generated query must parse"),
                    target,
                    disposition,
                )],
            )
        }

        /// One empty run over an exact normalized selection.
        fn run(selection: RunSelection) -> Run {
            Run::selected(
                selection,
                options(),
                RunSummary::from_outcomes(snapshot('a'), Mode::Test, Vec::new())
                    .expect("the generated summary must build"),
            )
        }

        proptest! {
            #[test]
            fn renders_and_hashes_every_generated_selection_shape(
                name in "[a-z][a-z0-9_]{0,15}",
                owner_kind in OWNER_FREE..OWNER_VARIANTS,
                outside in any::<bool>(),
                changed in any::<bool>(),
            ) {
                let target = match owner_kind {
                    OWNER_FREE => target(&name),
                    OWNER_INHERENT => task_with_owner(
                        &name,
                        Owner::Inherent {
                            type_path: TypePath::parse("Worker")
                                .expect("the generated type path must parse"),
                        },
                    )
                    .target()
                    .clone(),
                    _ => task_with_owner(
                        &name,
                        Owner::Trait {
                            trait_path: TraitPath::parse("Execute")
                                .expect("the generated trait path must parse"),
                            type_path: TypePath::parse("Worker")
                                .expect("the generated type path must parse"),
                        },
                    )
                    .target()
                    .clone(),
                };
                let short = target.key().qualified();
                let full = format!(
                    "{}/{}:{}/{}",
                    target.key().target.package,
                    target.key().target.kind.name(),
                    target.key().target.name,
                    short,
                );
                let disposition = if outside {
                    FunctionDisposition::OutsideChange
                } else {
                    FunctionDisposition::Selected
                };
                let short_selection = selection(&short, target.clone(), disposition);
                let full_selection = selection(&full, target, disposition);
                let build = |selected: &FunctionSelection| {
                    if changed {
                        RunSelection::changed_functions(
                            Selector::parse("main..").expect("the selector must parse"),
                            selected,
                        )
                    } else {
                        RunSelection::functions(selected)
                    }
                };

                let short_run = run(build(&short_selection));
                let full_run = run(build(&full_selection));
                let document: serde_json::Value = serde_json::from_str(
                    short_run
                        .render()
                        .expect("the generated selection must render")
                        .lines()
                        .last()
                        .expect("the summary line must exist"),
                )
                .expect("the generated summary must parse");

                prop_assert_eq!(short_run.run_id(), full_run.run_id());
                prop_assert_eq!(
                    document.pointer("/selection/kind").and_then(serde_json::Value::as_str),
                    Some(if changed { "changed-functions" } else { "functions" }),
                );
                prop_assert_eq!(
                    document
                        .pointer("/selection/queries/0/disposition")
                        .and_then(serde_json::Value::as_str),
                    Some(disposition.name()),
                );
                prop_assert_eq!(
                    document
                        .pointer("/selection/queries/0/target/name")
                        .and_then(serde_json::Value::as_str),
                    Some(name.as_str()),
                );
                prop_assert_eq!(document.pointer("/selection/selector").is_some(), changed);
            }
        }
    }

    mod run {
        mod selected {
            use super::selection_owner_runs;
            use crate::evidence::{Run, SchemaVersion};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_selection_and_task_owner_identity(
                    lifetime in "life[a-z]{1,8}",
                    mutable in any::<bool>(),
                ) {
                    let qualifier = if mutable { "mut " } else { "" };
                    let argument = format!("&'{lifetime} {qualifier}Input");
                    for run in selection_owner_runs(&argument) {
                        prop_assert_eq!(run.schema_version(), SchemaVersion::V15);
                        let rebuilt = Run::selected(run.selection.clone(), run.options, run.summary.clone());
                        prop_assert_eq!(run.run_id(), rebuilt.run_id());
                        prop_assert_eq!(run, rebuilt);
                    }
                    for run in selection_owner_runs("Input") {
                        prop_assert_eq!(run.schema_version(), SchemaVersion::CURRENT);
                    }
                }
            }
        }

        use super::super::tests::run::selection_owner_runs;

        #[expect(
            clippy::expect_used,
            reason = "the generated schema witness must construct only valid fixture states"
        )]
        mod events {
            use super::super::super::tests::{
                contracts, key, options, render::exercise_planless_failure_variants,
                run::events::exercise_mutation_evidence_variants, snapshot, target, task,
                task_with_owner,
            };
            use crate::cli::Mode;
            use crate::evidence::{Error, Run, RunSelection, SchemaVersion, coverage_claim};
            use crate::failure::FailureClass;
            use crate::model::contract::{TestClass, Unit};
            use crate::model::function::{Owner, TraitPath, TypePath};
            use crate::model::selector::Selector;
            use crate::model::task::{
                CoverageClaim, Diagnostic, MutationApplicability, Observation, RunSummary, Task,
                TaskFailure, TaskOutcome, TaskScope, TerminalState, Withheld,
            };
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            /// One run in the given mode over exact generated outcomes.
            fn run(mode: Mode, outcomes: Vec<TaskOutcome>) -> Run {
                Run::new(
                    Selector::parse("HEAD").expect("the fixture selector must parse"),
                    options(),
                    RunSummary::from_outcomes(snapshot('a'), mode, outcomes)
                        .expect("the generated outcomes must record"),
                )
            }

            /// One coverage task carrying the source-level union claim.
            fn coverage_outcome() -> TaskOutcome {
                let function = key("covered");
                TaskOutcome {
                    task: Task::new(
                        target("covered"),
                        TaskScope::CoverageUnit {
                            unit: contracts::<Unit>(&function),
                        },
                    )
                    .expect("the coverage scope must build"),
                    state: TerminalState::Passed {
                        observation: Observation::blank().with_coverage_claim(
                            CoverageClaim::source_level_union(NonZeroUsize::MIN),
                        ),
                    },
                }
            }

            /// One mutation task whose exact projection generated no candidate.
            fn mutation_outcome() -> TaskOutcome {
                let function = key("mutated");
                TaskOutcome {
                    task: Task::new(
                        target("mutated"),
                        TaskScope::MutationUnit {
                            unit: contracts::<Unit>(&function),
                        },
                    )
                    .expect("the mutation scope must build"),
                    state: TerminalState::NotApplicable {
                        reason: MutationApplicability::NoGeneratedMutants,
                    },
                }
            }

            proptest! {
                #[test]
                fn selection_only_reference_owners_preserve_exact_identity(
                    lifetime in "life[a-z]{1,8}",
                    mutable in any::<bool>(),
                ) {
                    use crate::evidence::{Error, SchemaVersion};
                    let qualifier = if mutable { "mut " } else { "" };
                    for argument in [format!("&'{lifetime} {qualifier}Input"), format!("'{lifetime}"), "Wrapper<&Input>".to_owned()] {
                        for evidence in super::selection_owner_runs(&argument) {
                            proptest::prop_assert_eq!(evidence.schema_version(), SchemaVersion::V15);
                            let document = evidence.events().expect("events must compose").into_iter().map(|event| event.render()).collect::<Vec<_>>().join("\n");
                            let owner = format!("From<{argument}>");
                            proptest::prop_assert!(document.contains(&owner));
                            let count = format!("\"task_count\":{}", evidence.summary.count());
                            proptest::prop_assert!(document.contains(&count));
                            for number in SchemaVersion::V1.number()..SchemaVersion::V15.number() {
                                let schema_version = SchemaVersion::parse(&number.to_string()).expect("schema must parse");
                                let mut legacy = evidence.clone();
                                legacy.schema_version = schema_version;
                                proptest::prop_assert_eq!(legacy.events(), Err(Error::LegacyExtendedOwner { schema_version }));
                            }
                        }
                    }
                }

                #[test]
                fn preserves_capabilities_supported_by_each_generated_schema(
                    number in 1..=SchemaVersion::V15.number(),
                ) {
                    use super::super::super::tests::run::events::{binary_entrypoint_run, binary_entrypoint_selection_run};
                    let schema_version = SchemaVersion::parse(&number.to_string())
                        .expect("the generated legacy schema must parse");
                    let run = Run::selected(
                        RunSelection::AllFunctions {
                            selected: Vec::new(),
                            excluded: Vec::new(),
                        },
                        options(),
                        RunSummary::from_outcomes(snapshot('a'), Mode::Test, Vec::new())
                            .expect("the empty summary must compose"),
                    )
                    .with_schema_version_for_test(schema_version);

                    if schema_version < SchemaVersion::V13 {
                        prop_assert_eq!(run.events(), Err(Error::LegacyAllFunctions { schema_version }));
                    } else {
                        let document = run.events().expect("all-functions events must compose")
                            .into_iter().map(|event| event.render()).collect::<Vec<_>>().join("\n");
                        prop_assert!(document.contains("\"kind\":\"all-functions\""));
                    }
                    for version in [schema_version, SchemaVersion::V12] {
                        for fixture in [binary_entrypoint_run(), binary_entrypoint_selection_run()] {
                            let events = fixture.with_schema_version_for_test(version).events();
                            if version < SchemaVersion::V12 {
                                prop_assert_eq!(events, Err(Error::LegacyBinaryEntrypoint { schema_version: version }));
                            } else {
                                let document = events.expect("binary entrypoint events must compose")
                                    .into_iter().map(|event| event.render()).collect::<Vec<_>>().join("\n");
                                prop_assert!(document.contains("\"visibility\":\"binary-entrypoint\""));
                            }
                        }
                    }
                }

                #[test]
                fn refuses_every_generated_distinct_legacy_owner_pair(
                    first_leaf in "[A-Z][A-Za-z0-9_]{0,7}",
                    second_leaf in "[A-Z][A-Za-z0-9_]{0,7}",
                ) {
                    let first = format!("Dag<NestedWorkflow<{first_leaf}>>");
                    let second = format!("RawWorkflow<{second_leaf}>");
                    for version in super::super::super::tests::LEGACY_SCHEMAS {
                        let run = super::super::super::tests::legacy_owner_collision(
                            version,
                            &first,
                            &second,
                        );
                        let error = run.events()
                            .expect_err("every lossy legacy projection must refuse");

                        super::super::super::tests::assert_legacy_owner_collision(
                            &error,
                            version,
                            &first,
                            &second,
                        );
                    }
                }

                #[test]
                fn refuses_every_generated_run_wide_legacy_prefix_widening(
                    reverse_current_order in any::<bool>(),
                ) {
                    for (shape, class) in super::super::super::tests::LEGACY_SCOPE_CASES {
                        for schema_version in super::super::super::tests::LEGACY_SCHEMAS {
                            let run = super::super::super::tests::legacy_prefix_relation_run_for_scope(
                                schema_version,
                                shape,
                                class,
                                super::super::super::tests::LegacyPrefixRelation::Widening,
                                reverse_current_order,
                            );

                            super::super::super::tests::final_legacy_prefix_widening_assertion(
                                &run,
                                schema_version,
                                class,
                                super::super::super::tests::LegacyEvidenceEntrypoint::Events,
                                reverse_current_order,
                            );
                        }
                    }
                }

                #[test]
                fn refuses_every_generated_interposed_legacy_prefix_widening(
                    reverse_current_order in any::<bool>(),
                ) {
                    for class in [TestClass::Unit, TestClass::Property] {
                        for schema_version in super::super::super::tests::LEGACY_SCHEMAS {
                            let run = super::super::super::tests::legacy_interposed_prefix_widening_run(
                                schema_version,
                                class,
                                reverse_current_order,
                            );

                            super::super::super::tests::final_interposed_legacy_prefix_widening_assertion(
                                &run,
                                schema_version,
                                class,
                                super::super::super::tests::LegacyEvidenceEntrypoint::Events,
                                reverse_current_order,
                            );
                        }
                        super::super::super::tests::assert_interposed_v11_exactness(
                            super::super::super::tests::LegacyEvidenceEntrypoint::Events,
                            class,
                            reverse_current_order,
                        );
                    }
                }

                #[test]
                fn v7_distinguishes_every_same_named_inherent_and_trait_method_in_failures_and_refusals(
                    name_suffix in "[a-z]{1,17}",
                    type_suffix in "[a-z]{1,8}",
                    trait_suffix in "[a-z]{1,8}",
                    detail in "[a-z]{1,24}",
                ) {
                    let name = format!("method_{name_suffix}");
                    let type_name = format!("Type{type_suffix}");
                    let trait_name = format!("Trait{trait_suffix}");
                    let type_path = TypePath::parse(&type_name)
                        .expect("the generated type path must parse");
                    let trait_path = TraitPath::parse(&trait_name)
                        .expect("the generated trait path must parse");
                    let tasks = [
                        task_with_owner(
                            &name,
                            Owner::Inherent {
                                type_path: type_path.clone(),
                            },
                        ),
                        task_with_owner(
                            &name,
                            Owner::Trait {
                                trait_path,
                                type_path,
                            },
                        ),
                    ];
                    let failed = tasks.clone().map(|task| TaskOutcome {
                        task,
                        state: TerminalState::Failed {
                            observation: Observation::blank(),
                            failure: TaskFailure::ZeroTestsSelected,
                        },
                    });
                    let refused = tasks.map(|task| TaskOutcome {
                        task,
                        state: TerminalState::Refused {
                            class: FailureClass::Tooling,
                            detail: Diagnostic::bounded(&detail),
                        },
                    });

                    let events = [
                        run(Mode::Test, Vec::from(failed))
                            .with_schema_version_for_test(SchemaVersion::V7)
                            .events()
                            .expect("the generated failures must compose"),
                        run(Mode::Test, Vec::from(refused))
                            .with_schema_version_for_test(SchemaVersion::V7)
                            .events()
                            .expect("the generated refusals must compose"),
                    ];
                    let observed = events
                        .iter()
                        .flat_map(|run_events| run_events.iter().take(2))
                        .map(|event| {
                            let parsed: serde_json::Value = serde_json::from_str(&event.render())
                                .expect("the generated terminal event must parse");
                            [
                                "/failure/target_detail/name",
                                "/failure/target_detail/owner/kind",
                                "/failure/target_detail/owner/type_path",
                                "/failure/target_detail/owner/trait_path",
                            ]
                            .map(|pointer| {
                                parsed
                                    .pointer(pointer)
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_owned)
                            })
                        })
                        .collect::<Vec<_>>();
                    let identities = [
                        [
                            Some(name.clone()),
                            Some("inherent".to_owned()),
                            Some(type_name.clone()),
                            None,
                        ],
                        [
                            Some(name),
                            Some("trait".to_owned()),
                            Some(type_name),
                            Some(trait_name),
                        ],
                    ];
                    let expected = [identities.clone(), identities].concat();

                    prop_assert_eq!(observed, expected);
                }

                #[test]
                fn renders_every_schema_and_terminal_state(detail in "[a-z]{1,24}") {
                    exercise_planless_failure_variants();
                    exercise_mutation_evidence_variants();
                    let versions = [
                        SchemaVersion::V1,
                        SchemaVersion::V2,
                        SchemaVersion::V3,
                        SchemaVersion::V4,
                        SchemaVersion::V5,
                        SchemaVersion::V6,
                        SchemaVersion::V7,
                        SchemaVersion::V8,
                        SchemaVersion::V9,
                        SchemaVersion::V10,
                        SchemaVersion::V11,
                    ];
                    for version in versions {
                        let outcomes = vec![
                            TaskOutcome {
                                task: task("passed"),
                                state: TerminalState::Passed {
                                    observation: Observation::blank(),
                                },
                            },
                            TaskOutcome {
                                task: task("failed"),
                                state: TerminalState::Failed {
                                    observation: Observation::blank(),
                                    failure: TaskFailure::ZeroTestsSelected,
                                },
                            },
                            TaskOutcome {
                                task: task("refused"),
                                state: TerminalState::Refused {
                                    class: FailureClass::Tooling,
                                    detail: Diagnostic::bounded(&detail),
                                },
                            },
                            TaskOutcome {
                                task: task("withheld"),
                                state: TerminalState::Withheld {
                                    reason: Withheld::Cancelled,
                                },
                            },
                        ];
                        let rendered = run(Mode::Test, outcomes)
                            .with_schema_version_for_test(version)
                            .render()
                            .expect("every generated schema must compose");

                        let events = rendered
                            .lines()
                            .map(|line| {
                                serde_json::from_str::<serde_json::Value>(line)
                                    .expect("every generated event must parse")
                            })
                            .collect::<Vec<_>>();
                        let failed = events
                            .iter()
                            .find(|event| event["state"] == "failed")
                            .and_then(|event| event.get("failure"))
                            .expect("the failed task must carry failure evidence");
                        let refused = events
                            .iter()
                            .find(|event| event["state"] == "refused")
                            .and_then(|event| event.get("failure"))
                            .expect("the refused task must carry failure evidence");
                        let extended = matches!(
                            version,
                            SchemaVersion::V6
                                | SchemaVersion::V7
                                | SchemaVersion::V8
                                | SchemaVersion::V9
                                | SchemaVersion::V10
                                | SchemaVersion::V11
                        );
                        let structured = matches!(
                            version,
                            SchemaVersion::V7
                                | SchemaVersion::V8
                                | SchemaVersion::V9
                                | SchemaVersion::V10
                                | SchemaVersion::V11
                        );

                        for failure in [failed, refused] {
                            prop_assert_eq!(failure.get("checked").is_some(), extended);
                            prop_assert_eq!(failure.get("target_detail").is_some(), structured);
                            prop_assert_eq!(failure.get("contracts").is_some(), structured);
                            let target_detail = failure.get("target_detail");
                            prop_assert_eq!(
                                target_detail
                                    .and_then(|identity| identity.get("name"))
                                    .is_some(),
                                structured
                            );
                            prop_assert_eq!(
                                target_detail
                                    .and_then(|identity| identity.get("owner"))
                                    .is_some(),
                                structured
                            );
                        }

                        prop_assert!(rendered.contains(&detail));
                        prop_assert!(rendered.contains("\"state\":\"passed\""));
                        prop_assert!(rendered.contains("\"state\":\"failed\""));
                        prop_assert!(rendered.contains("\"state\":\"refused\""));
                        prop_assert!(rendered.contains("\"state\":\"cancelled\""));

                        let mutation = run(Mode::Mutation, vec![mutation_outcome()])
                            .with_schema_version_for_test(version)
                            .render()
                            .expect("every mutation-applicability schema must compose");
                        if version >= SchemaVersion::V10 {
                            prop_assert!(mutation.contains("\"state\":\"not_applicable\""));
                            prop_assert!(mutation.contains("\"verdict\":\"not_applicable\""));
                            prop_assert!(mutation.contains("\"mutation_applicability\""));
                        } else {
                            prop_assert!(mutation.contains("\"state\":\"passed\""));
                            prop_assert!(mutation.contains("\"verdict\":\"passed\""));
                            prop_assert!(mutation.contains("\"mutation_evidence\""));
                            prop_assert!(!mutation.contains("\"mutation_applicability\""));
                        }
                    }

                    let coverage = run(Mode::Coverage, vec![coverage_outcome()])
                        .render()
                        .expect("the generated coverage evidence must compose");
                    let mutation = run(Mode::Mutation, vec![mutation_outcome()])
                        .render()
                        .expect("the generated mutation evidence must compose");
                    prop_assert!(coverage.contains("\"coverage_claim\""));
                    prop_assert!(mutation.contains("\"mutation_applicability\""));
                    prop_assert!(mutation.contains("\"reason\":\"no_generated_mutants\""));

                    let mut calls: u8 = 0;
                    let mut refuse_summary = |claim| {
                        calls = calls.wrapping_add(1);
                        if calls == 1 {
                            coverage_claim(claim)
                        } else {
                            Err(Error::IntegerOutOfRange {
                                domain: "generated function count",
                                value: 2,
                            })
                        }
                    };
                    let refusal = run(Mode::Coverage, vec![coverage_outcome()])
                        .composed_events(&mut refuse_summary)
                        .expect_err("the generated summary refusal must propagate");
                    let is_integer_refusal = matches!(refusal, Error::IntegerOutOfRange { .. });
                    prop_assert!(is_integer_refusal);
                }
            }
        }

        #[expect(
            clippy::expect_used,
            reason = "the generated schema witness must construct only valid fixture states"
        )]
        mod render {
            use crate::evidence::SchemaVersion;
            use crate::model::contract::TestClass;
            use proptest::prelude::{ProptestConfig, any, proptest};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(16))]

                #[test]
                fn preserves_binary_entrypoint_documents_from_v12(
                    number in SchemaVersion::V1.number()..=SchemaVersion::V15.number(),
                ) {
                    use super::super::super::tests::run::events::{binary_entrypoint_run, binary_entrypoint_selection_run};
                    use crate::evidence::Error;
                    let schema_version = SchemaVersion::parse(&number.to_string()).expect("schema must parse");
                    for version in [schema_version, SchemaVersion::V12] {
                        for fixture in [binary_entrypoint_run(), binary_entrypoint_selection_run()] {
                            let document = fixture.with_schema_version_for_test(version).render();
                            if version < SchemaVersion::V12 {
                                proptest::prop_assert_eq!(document, Err(Error::LegacyBinaryEntrypoint { schema_version: version }));
                            } else {
                                let rendered = document.expect("binary entrypoint document must compose");
                                proptest::prop_assert!(rendered.contains("\"visibility\":\"binary-entrypoint\""));
                            }
                        }
                    }
                }

                #[test]
                fn selection_only_reference_owners_preserve_exact_identity(
                    lifetime in "life[a-z]{1,8}",
                    mutable in any::<bool>(),
                ) {
                    use crate::evidence::{Error, SchemaVersion};
                    let qualifier = if mutable { "mut " } else { "" };
                    for argument in [format!("&'{lifetime} {qualifier}Input"), format!("'{lifetime}"), "Wrapper<&Input>".to_owned()] {
                        for evidence in super::selection_owner_runs(&argument) {
                            proptest::prop_assert_eq!(evidence.schema_version(), SchemaVersion::V15);
                            let document = evidence.render().expect("document must compose");
                            let owner = format!("From<{argument}>");
                            proptest::prop_assert!(document.contains(&owner));
                            let count = format!("\"task_count\":{}", evidence.summary.count());
                            proptest::prop_assert!(document.contains(&count));
                            for number in SchemaVersion::V1.number()..SchemaVersion::V15.number() {
                                let schema_version = SchemaVersion::parse(&number.to_string()).expect("schema must parse");
                                let mut legacy = evidence.clone();
                                legacy.schema_version = schema_version;
                                proptest::prop_assert_eq!(legacy.render(), Err(Error::LegacyExtendedOwner { schema_version }));
                            }
                        }
                    }
                }

                #[test]
                fn reference_owner_documents_preserve_lifetimes_and_refuse_legacy(
                    name in "[A-Z][a-z]{1,8}",
                    lifetime in "life[a-z]{1,8}",
                    mutable in any::<bool>(),
                    version in SchemaVersion::V1.number()..SchemaVersion::V15.number(),
                ) {
                    use crate::cli::Mode;
                    use crate::evidence::{Error, Run};
                    use crate::model::selector::Selector;
                    use crate::model::task::{Observation, RunSummary, TaskOutcome, TerminalState};
                    let qualifier = if mutable { "mut " } else { "" };
                    let argument = format!("&'{lifetime} {qualifier}{name}");
                    let run = Run::new(
                        Selector::parse("HEAD").expect("selector must parse"),
                        super::super::super::tests::options(),
                        RunSummary::from_outcomes(super::super::super::tests::snapshot('a'), Mode::Test,
                            vec![TaskOutcome {
                                task: super::super::super::tests::generic_trait_task(&argument),
                                state: TerminalState::Passed { observation: Observation::blank() },
                            }]).expect("summary must build"),
                    );
                    let rendered = run.render().expect("reference owner must render");
                    proptest::prop_assert!(rendered.contains(&argument));
                    let schema_version = SchemaVersion::parse(&version.to_string()).expect("schema must parse");
                    proptest::prop_assert_eq!(
                        run.with_schema_version_for_test(schema_version).render(),
                        Err(Error::LegacyExtendedOwner { schema_version }),
                    );
                }

                #[test]
                fn refuses_every_generated_document_with_a_legacy_owner_collision(
                    first_leaf in "[A-Z][A-Za-z0-9_]{0,7}",
                    second_leaf in "[A-Z][A-Za-z0-9_]{0,7}",
                ) {
                    let first = format!("Dag<NestedWorkflow<{first_leaf}>>");
                    let second = format!("RawWorkflow<{second_leaf}>");
                    for version in super::super::super::tests::LEGACY_SCHEMAS {
                        let run = super::super::super::tests::legacy_owner_collision(
                            version,
                            &first,
                            &second,
                        );
                        let error = run.render()
                            .expect_err("every lossy legacy document must refuse");

                        super::super::super::tests::assert_legacy_owner_collision(
                            &error,
                            version,
                            &first,
                            &second,
                        );
                    }
                }

                #[test]
                fn refuses_every_generated_run_wide_legacy_prefix_widening(
                    reverse_current_order in any::<bool>(),
                ) {
                    for (shape, class) in super::super::super::tests::LEGACY_SCOPE_CASES {
                        for schema_version in super::super::super::tests::LEGACY_SCHEMAS {
                            let run = super::super::super::tests::legacy_prefix_relation_run_for_scope(
                                schema_version,
                                shape,
                                class,
                                super::super::super::tests::LegacyPrefixRelation::Widening,
                                reverse_current_order,
                            );

                            super::super::super::tests::final_legacy_prefix_widening_assertion(
                                &run,
                                schema_version,
                                class,
                                super::super::super::tests::LegacyEvidenceEntrypoint::Render,
                                reverse_current_order,
                            );
                        }
                    }
                }

                #[test]
                fn refuses_every_generated_interposed_legacy_prefix_widening(
                    reverse_current_order in any::<bool>(),
                ) {
                    for class in [TestClass::Unit, TestClass::Property] {
                        for schema_version in super::super::super::tests::LEGACY_SCHEMAS {
                            let run = super::super::super::tests::legacy_interposed_prefix_widening_run(
                                schema_version,
                                class,
                                reverse_current_order,
                            );

                            super::super::super::tests::final_interposed_legacy_prefix_widening_assertion(
                                &run,
                                schema_version,
                                class,
                                super::super::super::tests::LegacyEvidenceEntrypoint::Render,
                                reverse_current_order,
                            );
                        }
                        super::super::super::tests::assert_interposed_v11_exactness(
                            super::super::super::tests::LegacyEvidenceEntrypoint::Render,
                            class,
                            reverse_current_order,
                        );
                    }
                }

                #[test]
                fn renders_every_supported_generic_owner_argument(
                    argument in "[A-Za-z][A-Za-z0-9_]{0,7}",
                ) {
                    super::super::super::tests::assert_legacy_generic_order();
                    super::super::super::tests::assert_every_owner_shape_renders(&argument);
                    super::super::super::tests::assert_every_task_scope_renders();
                    super::super::super::tests::assert_composed_event_refusals_propagate();
                }
            }
        }
    }

    mod legacy_contract_prefix_widening {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::contract::TestClass;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_every_generated_closed_proof_exactly(
                            class in prop_oneof![
                                Just(TestClass::Unit),
                                Just(TestClass::Property),
                            ],
                            argument in "[A-Z][a-z]{0,7}",
                        ) {
                            let widening = super::super::super::super::super::tests::legacy_prefix_widening_proof_for(
                                class,
                                &argument,
                            );
                            let module = class.module_name();
                            let expected = format!(
                                "current {class} contract prefixes \
                                 {module}::error::from::{} and \
                                 {module}::error::from::from::x to strict ancestor \
                                 {module}::error::from::from and descendant \
                                 {module}::error::from::from::x",
                                argument.to_ascii_lowercase(),
                            );

                            prop_assert_eq!(widening.to_string(), expected);
                        }
                    }
                }
            }
        }
    }

    mod error {
        mod fmt {
            mod display {
                #[expect(
                    clippy::expect_used,
                    reason = "the generated refusal must expose its exact display contract"
                )]
                mod fmt {
                    use crate::evidence::json;
                    use crate::evidence::{Error, SchemaVersion};
                    use crate::model::contract::TestClass;
                    use crate::model::repository::Error as RepositoryError;
                    use proptest::prelude::*;

                    const ARTIFACT_BOUNDARY: usize = 1024;
                    const ARTIFACT_END: usize = 2048;

                    proptest! {
                        #[test]
                        fn renders_capability_refusals_exactly(number in SchemaVersion::V1.number()..SchemaVersion::V15.number()) {
                            let schema_version = SchemaVersion::parse(&number.to_string()).expect("schema must parse");
                            for (error, capability) in [
                                (Error::LegacyExtendedOwner { schema_version }, "reference or lifetime arguments"),
                                (Error::LegacyAllFunctions { schema_version }, "all-functions selection"),
                                (Error::LegacyBinaryEntrypoint { schema_version }, "binary-entrypoint contracts"),
                            ] {
                                prop_assert_eq!(error.to_string(), format!("evidence schema {number} cannot represent {capability}"));
                            }
                        }

                        #[test]
                        fn renders_every_generated_error_variant(
                            first in "[a-z][a-z0-9_]{0,7}::Error",
                            second in "[a-z][a-z0-9_]{0,7}::Error",
                            version in "[A-Za-z0-9]{1,8}",
                            value in any::<usize>(),
                            limit in 0..ARTIFACT_BOUNDARY,
                            length in ARTIFACT_BOUNDARY..ARTIFACT_END,
                        ) {
                            prop_assume!(first != second);
                            let collision = super::super::super::super::super::tests::legacy_owner_collision(
                                SchemaVersion::V10,
                                &first,
                                &second,
                            )
                            .events()
                            .expect_err("the lossy schema must refuse");
                            let widening = super::super::super::super::super::tests::legacy_prefix_widening(
                                SchemaVersion::V10,
                                TestClass::Property,
                            );
                            let unsupported_rendered = format!(
                                "evidence schema version {version:?} is not supported by this build"
                            );
                            let integer_rendered = format!(
                                "generated function count {value} cannot fit the evidence integer carrier"
                            );
                            let artifact_rendered = format!(
                                "artifact presentation path could not be composed: path is {length} bytes, above the {limit}-byte limit"
                            );
                            let Error::LegacyTaskIdentityCollision {
                                collision: collision_proof,
                            } = &collision else {
                                return Err(TestCaseError::fail(format!(
                                    "expected a legacy collision, observed {collision:?}"
                                )));
                            };
                            prop_assert_eq!(
                                collision_proof.schema_version(),
                                SchemaVersion::V10
                            );
                            prop_assert!(collision_proof.first() < collision_proof.second());
                            let collision_rendered = format!(
                                "evidence schema {} projects distinct tasks {} and {} to {}",
                                collision_proof.schema_version(),
                                collision_proof.first(),
                                collision_proof.second(),
                                collision_proof.projected()
                            );
                            let observed = [
                                Error::from(json::Error::EmptyKey),
                                Error::UnsupportedSchemaVersion { version },
                                Error::IntegerOutOfRange {
                                    domain: "generated function count",
                                    value,
                                },
                                Error::ArtifactPath {
                                    source: RepositoryError::TooLong {
                                        domain: "path",
                                        limit,
                                        length,
                                    },
                                },
                                collision,
                                widening,
                            ]
                            .map(|error| error.to_string());

                            prop_assert_eq!(
                                observed,
                                [
                                    "evidence could not be composed: an object key must not be empty".to_owned(),
                                    unsupported_rendered,
                                    integer_rendered,
                                    artifact_rendered,
                                    collision_rendered,
                                    "evidence schema 10 projects current property contract prefixes proptests::error::from::alpha and proptests::error::from::from::x to strict ancestor proptests::error::from::from and descendant proptests::error::from::from::x".to_owned(),
                                ]
                            );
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
                #[expect(
                    clippy::expect_used,
                    reason = "the generated refusal must expose its exact source contract"
                )]
                mod source {
                    use crate::evidence::json;
                    use crate::evidence::{Error, SchemaVersion};
                    use crate::model::contract::TestClass;
                    use crate::model::repository::Error as RepositoryError;
                    use core::error::Error as _;
                    use proptest::prelude::*;

                    const ARTIFACT_BOUNDARY: usize = 1024;
                    const ARTIFACT_END: usize = 2048;

                    proptest! {
                        #[test]
                        fn exposes_only_generated_underlying_error_sources(
                            version in prop_oneof![
                                Just(SchemaVersion::V1),
                                Just(SchemaVersion::V2),
                                Just(SchemaVersion::V3),
                                Just(SchemaVersion::V4),
                                Just(SchemaVersion::V5),
                                Just(SchemaVersion::V6),
                                Just(SchemaVersion::V7),
                                Just(SchemaVersion::V8),
                                Just(SchemaVersion::V9),
                                Just(SchemaVersion::V10),
                            ],
                            unsupported in "[A-Za-z0-9]{1,8}",
                            value in any::<usize>(),
                            limit in 0..ARTIFACT_BOUNDARY,
                            length in ARTIFACT_BOUNDARY..ARTIFACT_END,
                        ) {
                            let collision = super::super::super::super::super::tests::legacy_owner_collision(
                                version,
                                "process::Error",
                                "selection::Error",
                            )
                            .events()
                            .expect_err("the lossy schema must refuse");
                            let widening = super::super::super::super::super::tests::legacy_prefix_widening(
                                version,
                                TestClass::Unit,
                            );

                            let observed = [
                                Error::from(json::Error::EmptyKey),
                                Error::ArtifactPath {
                                    source: RepositoryError::TooLong {
                                        domain: "path",
                                        limit,
                                        length,
                                    },
                                },
                                Error::UnsupportedSchemaVersion {
                                    version: unsupported,
                                },
                                Error::IntegerOutOfRange {
                                    domain: "generated function count",
                                    value,
                                },
                                Error::LegacyExtendedOwner { schema_version: version },
                                collision,
                                widening,
                            ]
                            .map(|error| error.source().map(ToString::to_string));

                            prop_assert_eq!(
                                observed,
                                [
                                    Some("an object key must not be empty".to_owned()),
                                    Some(format!(
                                        "path is {length} bytes, above the {limit}-byte limit"
                                    )),
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                ]
                            );
                        }
                    }
                }
            }
        }
    }

    mod schema_version {
        mod number {
            use crate::evidence::SchemaVersion;
            use proptest::prelude::*;

            const VERSION_1: u64 = 1;
            const VERSION_2: u64 = 2;
            const VERSION_3: u64 = 3;
            const VERSION_4: u64 = 4;
            const VERSION_5: u64 = 5;
            const VERSION_6: u64 = 6;
            const VERSION_7: u64 = 7;
            const VERSION_8: u64 = 8;
            const VERSION_9: u64 = 9;
            const VERSION_10: u64 = 10;
            const VERSION_11: u64 = 11;
            const VERSION_12: u64 = 12;
            const VERSION_13: u64 = 13;
            const VERSION_14: u64 = 14;
            const VERSION_15: u64 = 15;

            proptest! {
                #[test]
                fn preserves_every_supported_wire_number(
                    (version, number) in prop_oneof![
                        Just((SchemaVersion::V1, VERSION_1)),
                        Just((SchemaVersion::V2, VERSION_2)),
                        Just((SchemaVersion::V3, VERSION_3)),
                        Just((SchemaVersion::V4, VERSION_4)),
                        Just((SchemaVersion::V5, VERSION_5)),
                        Just((SchemaVersion::V6, VERSION_6)),
                        Just((SchemaVersion::V7, VERSION_7)),
                        Just((SchemaVersion::V8, VERSION_8)),
                        Just((SchemaVersion::V9, VERSION_9)),
                        Just((SchemaVersion::V10, VERSION_10)),
                        Just((SchemaVersion::V11, VERSION_11)),
                        Just((SchemaVersion::V12, VERSION_12)),
                        Just((SchemaVersion::V13, VERSION_13)),
                        Just((SchemaVersion::V14, VERSION_14)),
                        Just((SchemaVersion::V15, VERSION_15)),
                    ],
                ) {
                    prop_assert_eq!(version.number(), number);
                }
            }
        }

        mod parse {
            use crate::evidence::{Error, SchemaVersion};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn round_trips_every_supported_wire_number(
                    (wire, expected) in prop_oneof![
                        Just(("1", SchemaVersion::V1)),
                        Just(("2", SchemaVersion::V2)),
                        Just(("3", SchemaVersion::V3)),
                        Just(("4", SchemaVersion::V4)),
                        Just(("5", SchemaVersion::V5)),
                        Just(("6", SchemaVersion::V6)),
                        Just(("7", SchemaVersion::V7)),
                        Just(("8", SchemaVersion::V8)),
                        Just(("9", SchemaVersion::V9)),
                        Just(("10", SchemaVersion::V10)),
                        Just(("11", SchemaVersion::V11)),
                        Just(("12", SchemaVersion::V12)),
                        Just(("13", SchemaVersion::V13)),
                        Just(("14", SchemaVersion::V14)),
                        Just(("15", SchemaVersion::V15)),
                    ],
                ) {
                    prop_assert_eq!(SchemaVersion::parse(wire), Ok(expected));
                }

                #[test]
                fn rejects_every_generated_unsupported_wire_number(wire in "[0-9a-z.]{0,8}") {
                    prop_assume!(!matches!(
                        wire.as_str(),
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "10" | "11" | "12" | "13" | "14" | "15"
                    ));
                    let expected = Error::UnsupportedSchemaVersion {
                        version: wire.clone(),
                    };

                    prop_assert_eq!(SchemaVersion::parse(&wire), Err(expected));
                }
            }
        }
    }

    mod planless_git_stage {
        mod planless {
            use crate::evidence::{PlanlessGitStage, PlanlessStage};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn projects_every_generated_git_stage(
                    (stage, expected) in prop_oneof![
                        Just((PlanlessGitStage::Preflight, PlanlessStage::Preflight)),
                        Just((PlanlessGitStage::Resolve, PlanlessStage::Resolve)),
                        Just((PlanlessGitStage::Discovery, PlanlessStage::Discovery)),
                    ],
                ) {
                    prop_assert_eq!(stage.planless(), expected);
                }
            }
        }
    }

    mod planless_failure {
        #[expect(
            clippy::expect_used,
            reason = "generated valid cancellation presentations must parse"
        )]
        mod child_before_start {
            use crate::evidence::tests::render::expected_prior_children;
            use crate::evidence::tests::render::{child_request, prior_children};
            use crate::evidence::{
                PlanlessCancellationCause, PlanlessChildStage, PlanlessFailure, planless_failure,
            };
            use crate::failure::FailureClass;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_every_generated_cause_and_prior_child_order(
                    count in usize::MIN..4,
                    (cause, expected_cause) in prop_oneof![
                        Just((PlanlessCancellationCause::Interrupt, "interrupt")),
                        Just((PlanlessCancellationCause::FailFast, "fail_fast")),
                        Just((PlanlessCancellationCause::Poisoned, "poisoned")),
                    ],
                ) {
                    let expected_children = serde_json::Value::Array(expected_prior_children(count));
                    let failure = PlanlessFailure::child_before_start(
                        PlanlessChildStage::Probe, child_request(), cause, FailureClass::Tooling,
                        "cancelled", prior_children(count),
                    );

                    let value: serde_json::Value = serde_json::from_str(&planless_failure(&failure).render()).expect("generated cancellation JSON");

                    prop_assert_eq!(value.pointer("/cause").and_then(serde_json::Value::as_str), Some(expected_cause));
                    prop_assert_eq!(value.pointer("/state/kind").and_then(serde_json::Value::as_str), Some("before_start"));
                    prop_assert_eq!(value.get("children"), (count > 0).then_some(&expected_children));
                    if count == 0 { prop_assert!(value.get("children").is_none()); }
                    prop_assert!(value.pointer("/state/child").is_none());
                }
            }
        }

        #[expect(
            clippy::expect_used,
            reason = "generated valid cancellation presentations must parse"
        )]
        mod child_started {
            use crate::evidence::tests::render::expected_prior_children;
            use crate::evidence::tests::render::{
                child_request, child_with_stdout, prior_children,
            };
            use crate::evidence::{
                PlanlessCancellationCause, PlanlessChildStage, PlanlessFailure, planless_failure,
            };
            use crate::failure::FailureClass;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_every_generated_cause_and_prior_child_order(
                    count in usize::MIN..4,
                    (cause, expected_cause) in prop_oneof![
                        Just((PlanlessCancellationCause::Interrupt, "interrupt")),
                        Just((PlanlessCancellationCause::FailFast, "fail_fast")),
                        Just((PlanlessCancellationCause::Poisoned, "poisoned")),
                    ],
                    payload in "[a-z]{1,12}",
                ) {
                    let expected_children = serde_json::Value::Array(expected_prior_children(count));
                    let failure = PlanlessFailure::child_started(
                        PlanlessChildStage::Probe, child_request(), cause, FailureClass::Tooling,
                        "cancelled", child_with_stdout(&payload), prior_children(count),
                    );

                    let value: serde_json::Value = serde_json::from_str(&planless_failure(&failure).render()).expect("generated cancellation JSON");

                    prop_assert_eq!(value.pointer("/cause").and_then(serde_json::Value::as_str), Some(expected_cause));
                    prop_assert_eq!(value.pointer("/state/kind").and_then(serde_json::Value::as_str), Some("started_and_reaped"));
                    prop_assert_eq!(value.get("children"), (count > 0).then_some(&expected_children));
                    if count == 0 { prop_assert!(value.get("children").is_none()); }
                    prop_assert_eq!(value.pointer("/state/child/stdout/retained").and_then(serde_json::Value::as_str), Some(payload.as_str()));
                    prop_assert_eq!(value.pointer("/state/child/completion/exit").and_then(serde_json::Value::as_str), Some("exit code 9"));
                }
            }
        }

        mod child_refusal {
            use crate::evidence::{PlanlessCause, PlanlessChildStage, PlanlessFailure};
            use crate::failure::FailureClass;
            use crate::model::task::Observation;
            use crate::process::{ChildRequest, ChildResult, Completion, StdoutCapture};
            use proptest::prelude::*;
            use std::path::PathBuf;

            proptest! {
                #[test]
                fn retains_every_generated_stage_and_detail(
                    stage in prop_oneof![
                        Just(PlanlessChildStage::Metadata),
                        Just(PlanlessChildStage::Probe),
                        Just(PlanlessChildStage::ContractMapping),
                    ],
                    detail in "[a-z]{1,24}",
                ) {
                    let failure = PlanlessFailure::child_refusal(
                        stage,
                        ChildRequest {
                            program: "cargo".to_owned(),
                            arguments: vec!["--version".to_owned()],
                            directory: PathBuf::from("/repo"),
                            environment: Vec::new(),
                            stdout_capture: StdoutCapture::Structured,
                        },
                        FailureClass::Tooling,
                        &detail,
                        ChildResult {
                            completion: Completion::Succeeded,
                            observation: Observation::blank(),
                        },
                    );

                    prop_assert_eq!(failure.cause(), PlanlessCause::Open);
                }
            }
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "the generated V8 provenance witness uses valid fixture paths"
    )]
    mod v8_provenance {
        use super::super::planless_failure;
        use crate::evidence::{
            ArtifactRequestPresentation, CompletedChildPresentation, GitCallPresentation,
            GitInvocationPresentation, GitProjectionPresentation, GitSourceAcquisitionPresentation,
            PlanlessChildStage, PlanlessFailure, PlanlessGitStage, SourceAcquisitionPresentation,
        };
        use crate::failure::FailureClass;
        use crate::model::repository::AbsolutePath;
        use crate::model::task::Observation;
        use crate::process::{ChildRequest, ChildResult, Completion, StdoutCapture};
        use core::num::NonZeroU64;
        use proptest::prelude::*;
        use std::path::PathBuf;

        const MAX_ACQUISITIONS: usize = 4;
        const MAX_REST_CALLS: usize = 3;
        const MAX_REST_CHILDREN: usize = 4;

        fn request(program: String) -> ChildRequest {
            ChildRequest {
                program,
                arguments: Vec::new(),
                directory: PathBuf::from("/repo"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Structured,
            }
        }

        fn child() -> ChildResult {
            ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            }
        }

        fn git_call(acquisition: usize, call: usize) -> GitCallPresentation {
            let output = format!("/owned/{acquisition}-{call}");
            GitCallPresentation::new(
                GitInvocationPresentation::Repository {
                    arguments: vec![acquisition.to_string(), call.to_string()],
                },
                ArtifactRequestPresentation::new(
                    request("git".to_owned()),
                    AbsolutePath::parse(&output).expect("the generated path must parse"),
                    NonZeroU64::MIN,
                ),
                child(),
                u64::try_from(call).expect("the bounded call index must fit"),
            )
        }

        proptest! {
            #[test]
            fn child_refusals_are_nonempty_and_preserve_causal_order(
                rest_count in 0..MAX_REST_CHILDREN,
            ) {
                let first = CompletedChildPresentation::new(request("0".to_owned()), child());
                let rest = (1..=rest_count)
                    .map(|index| {
                        CompletedChildPresentation::new(request(index.to_string()), child())
                    })
                    .collect();
                let failure = PlanlessFailure::causal_child_refusal(
                    PlanlessChildStage::Probe,
                    first,
                    rest,
                    FailureClass::Contract,
                    "projection refused",
                );
                let value: serde_json::Value = serde_json::from_str(
                    &planless_failure(&failure).render(),
                )
                .expect("the generated V8 child refusal must parse");
                let children = value
                    .get("children")
                    .and_then(serde_json::Value::as_array)
                    .expect("V8 must carry a children array");
                let programs = children
                    .iter()
                    .map(|completed| {
                        completed
                            .pointer("/request/program")
                            .and_then(serde_json::Value::as_str)
                    })
                    .collect::<Vec<_>>();
                let expected = (0..=rest_count)
                    .map(|index| index.to_string())
                    .collect::<Vec<_>>();

                prop_assert_eq!(programs, expected.iter().map(String::as_str).map(Some).collect::<Vec<_>>());
                prop_assert!(value.get("request").is_none());
                prop_assert!(value.get("child").is_none());
            }

            #[test]
            fn source_refusals_preserve_every_acquisition_and_call_in_causal_order(
                acquisition_count in 1..MAX_ACQUISITIONS,
                rest_call_count in 0..MAX_REST_CALLS,
            ) {
                let mut generated = (0..acquisition_count)
                    .map(|acquisition| {
                        GitSourceAcquisitionPresentation::new(
                            format!("src/{acquisition}.rs"),
                            SourceAcquisitionPresentation::Present,
                            git_call(acquisition, 0),
                            (1..=rest_call_count)
                                .map(|call| git_call(acquisition, call))
                                .collect(),
                        )
                    });
                let first = generated
                    .next()
                    .expect("the generated acquisition sequence is non-empty");
                let failure = PlanlessFailure::causal_git_source_refusal(
                    PlanlessGitStage::Discovery,
                    GitProjectionPresentation::SourceRead,
                    first,
                    generated.collect(),
                    FailureClass::Repository,
                    "projection refused",
                );
                let value: serde_json::Value = serde_json::from_str(
                    &planless_failure(&failure).render(),
                )
                .expect("the generated V8 source refusal must parse");
                let rendered = value
                    .get("acquisitions")
                    .and_then(serde_json::Value::as_array)
                    .expect("V8 must carry an acquisitions array");

                prop_assert_eq!(rendered.len(), acquisition_count);
                for (acquisition_index, acquisition) in rendered.iter().enumerate() {
                    let expected_file = format!("src/{acquisition_index}.rs");
                    prop_assert_eq!(
                        acquisition
                            .get("file")
                            .and_then(serde_json::Value::as_str),
                        Some(expected_file.as_str())
                    );
                    let calls = acquisition
                        .get("calls")
                        .and_then(serde_json::Value::as_array)
                        .expect("V8 must carry a calls array");
                    let expected_call_count = rest_call_count
                        .checked_add(1)
                        .expect("the generated call count must fit");
                    prop_assert_eq!(calls.len(), expected_call_count);
                    for (call_index, call) in calls.iter().enumerate() {
                        let expected_acquisition = acquisition_index.to_string();
                        let expected_call = call_index.to_string();
                        prop_assert_eq!(
                            call.pointer("/invocation/arguments/0")
                                .and_then(serde_json::Value::as_str),
                            Some(expected_acquisition.as_str()),
                        );
                        prop_assert_eq!(
                            call.pointer("/invocation/arguments/1")
                                .and_then(serde_json::Value::as_str),
                            Some(expected_call.as_str()),
                        );
                    }
                }
            }
        }
    }

    mod planless_child_stage {
        mod child_planless_stage {
            use super::super::super::{
                PlanlessChildStage, PlanlessFailure, planless_child_refusal, planless_failure,
            };
            use crate::evidence::json::{Object, Value};
            use crate::failure::FailureClass;
            use crate::model::task::{Diagnostic, Observation};
            use crate::process::{ChildRequest, ChildResult, Completion, StdoutCapture};
            use proptest::prelude::*;
            use std::path::PathBuf;

            proptest! {
                #[test]
                fn renders_every_generated_child_refusal(
                    stage in prop_oneof![
                        Just(PlanlessChildStage::Metadata),
                        Just(PlanlessChildStage::Probe),
                        Just(PlanlessChildStage::ContractMapping),
                    ],
                    detail in "[a-z]{1,24}",
                ) {
                    let request = ChildRequest {
                        program: "cargo".to_owned(),
                        arguments: vec!["--version".to_owned()],
                        directory: PathBuf::from("/repo"),
                        environment: Vec::new(),
                        stdout_capture: StdoutCapture::Structured,
                    };
                    let child = ChildResult {
                        completion: Completion::Succeeded,
                        observation: Observation::blank(),
                    };
                    let diagnostic = Diagnostic::bounded(&detail);
                    let direct = Value::Object(Object::from_known(planless_child_refusal(
                        stage,
                        &request,
                        FailureClass::Tooling,
                        &diagnostic,
                        &child,
                    )));
                    let wrapped = planless_failure(&PlanlessFailure::child_refusal(
                        stage,
                        request,
                        FailureClass::Tooling,
                        &detail,
                        child,
                    ));
                    let expected_stage = match stage {
                        PlanlessChildStage::Metadata => "metadata",
                        PlanlessChildStage::Probe => "probe",
                        PlanlessChildStage::ContractMapping => "contract_mapping",
                    };
                    let stage_fragment = format!("\"stage\":\"{expected_stage}\"");
                    let detail_fragment = format!("\"detail\":\"{detail}\"");
                    let direct_rendered = direct.render();
                    let wrapped_rendered = wrapped.render();

                    prop_assert_eq!(&direct_rendered, &wrapped_rendered);
                    prop_assert!(wrapped_rendered.contains(&stage_fragment));
                    prop_assert!(wrapped_rendered.contains(&detail_fragment));
                }
            }
        }
    }
}
