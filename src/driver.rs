//! Select the requested changes and bind their evidence to the working checkout.

#![expect(
    clippy::pub_use,
    reason = "re-export typed coverage and report models through the driver facade"
)]
#![expect(
    clippy::self_named_module_files,
    reason = "the driver module follows the repository's named-file layout"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "present the orchestration in execution order"
)]
#![expect(
    clippy::question_mark_used,
    reason = "propagate each failed gate to its terminal report"
)]
#![expect(
    clippy::single_call_fn,
    reason = "give each run phase a named boundary"
)]
extern crate alloc;

mod report;

pub use self::report::{
    MutantReport, RetainedEvidence, RunEvidence, RunOutcome, RunOutcomeError, RunReport,
    ScopeEntry, ScopeFunctionRequest, ScopeRequest, SkipReason, SkippedFile, SourceLocation,
    VerificationEvidence, ZeroMutantFunction, ZeroMutantReason,
};

use crate::checkout::{Change, Checkout, CheckoutError, CheckoutFailure, Comparison, git_command};
use crate::coverage::{self, CoverageError, TargetItem};
pub use crate::coverage::{
    AxisCoverage, AxisCoverageError, CombinedCoverage, CoverageDetail, CoverageRow, FunctionHit,
    LineSpan, LineSpanError, Metrics, PrivateClientCoverage, PrivateClients, PrivateClientsError,
    SuiteCoverage, TestBatchFailure, TestsReport,
};
use crate::declaration::QualifiedDeclaration;
use crate::discovery::DiscoveryError;
use crate::equivalent::EquivalentError;
use crate::events::is_valid_mutant_witness;
use crate::execution::{ExecutionError, Observation};
use crate::foundation::{self, FoundationError};
use crate::mutation::{Candidate, Challenge, ExternalSuiteScope, MutantId, MutationCampaign};
use crate::nominal::NominalError;
use crate::selection::{self, Function, FunctionIdentity, SelectionError, SuiteKey, Target};
use crate::workspace::{
    ExternalTestTargets, PackageName, PathError, SourcePath, TargetKey, TargetKind, WorkspaceError,
    all_production_targets_at,
    graph::{
        external_test_targets, is_non_workspace_manifest, non_production_rust_reason,
        normalize_relative, testable_target_sources, workspace_member_packages, workspace_relative,
    },
};
use crate::{
    EditSpan, Journal, JournalEvent, NonBlankText, Status, SuiteClass, contains_edit,
    format_error_chain,
};
use alloc::collections::BTreeSet;
use alloc::collections::{BTreeMap, btree_map::Entry};
use alloc::string::FromUtf8Error;
use core::cmp::Ordering;
use core::fmt;
use core::iter;
use core::mem;
use core::num::NonZeroUsize;
use core::str::{self, Utf8Error};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf, StripPrefixError};
use std::process::Command;

/// One typed failure attributing mutation results to selected candidates.
#[derive(Debug)]
enum AttributionFailure {
    /// Runner emitted multiple observations for the same selected mutant ID.
    Duplicate(MutantId),
    /// Runner emitted an observation whose witness payload failed validation.
    InvalidWitness(MutantId),
    /// Selected mutants had no observation after a clean completion.
    Missing(Vec<MutantId>),
    /// Reviewed equivalence policy was contradicted by a test kill.
    PolicyContradictedByTest(MutantId),
    /// Reviewed equivalence policy did not emit its named lint.
    PolicyLintMissing(Vec<MutantId>),
    /// Reviewed equivalence policy could not be verified because proof or structure rejected the mutant.
    PolicyRejectedBeforeTests(MutantId),
    /// Runner emitted an observation for an unselected mutant ID.
    Unexpected(MutantId),
}

impl fmt::Display for AttributionFailure {
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow fields cleanly without ref patterns"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate(id) => write!(f, "duplicate mutation result {id}"),
            Self::InvalidWitness(id) => write!(f, "mutant {id} carried an invalid witness payload"),
            Self::Missing(ids) => {
                let joined = ids
                    .iter()
                    .map(|id| id.as_inner().as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "missing mutation results for [{joined}]")
            }
            Self::PolicyContradictedByTest(id) => {
                write!(
                    f,
                    "new equivalence policy for {id} is contradicted by a test failure"
                )
            }
            Self::PolicyLintMissing(ids) => {
                let joined = ids
                    .iter()
                    .map(|id| id.as_inner().as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "new equivalence policy for {joined} did not produce its named lint"
                )
            }
            Self::PolicyRejectedBeforeTests(id) => {
                write!(
                    f,
                    "new equivalence policy for {id} cannot be verified because the mutant was rejected before tests"
                )
            }
            Self::Unexpected(id) => write!(f, "unexpected mutation result {id}"),
        }
    }
}

/// Render ordered typed attribution failures as a single semicolon-separated diagnostic.
fn fmt_attribution_failures(failures: &[AttributionFailure]) -> String {
    failures
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Failure orchestrating scope resolution, foundation checks, coverage, or mutation campaigns.
#[derive(Debug, thiserror::Error)]
enum DriverError {
    /// Two selected production functions claimed ownership of the same mutant candidate.
    #[error("ambiguous function ownership for {id}")]
    AmbiguousFunctionOwnership {
        /// Contested mutant identifier.
        id: MutantId,
    },
    /// More than one Cargo target matched a policy mutation's package and file.
    #[error("ambiguous Cargo targets for policy mutation {id}")]
    AmbiguousPolicyTargets {
        /// Policy mutant identifier.
        id: MutantId,
    },
    /// Changed Rust source file belonged to more than one build target.
    #[error(
        "{} belongs to {count} build targets; target identity is ambiguous",
        path.display()
    )]
    AmbiguousTargetIdentity {
        /// Number of build targets owning the file.
        count: usize,
        /// Workspace-relative file path.
        path: PathBuf,
    },
    /// `cargo metadata` exited with a non-zero status.
    #[error("cargo metadata failed: {stderr}")]
    CargoMetadataFailed {
        /// Captured standard error output.
        stderr: String,
    },
    /// Checkout capture, Git comparison, or subprocess supervision failed.
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    /// Checkout attestation detected a superseding edit or terminal checkout failure.
    #[error(transparent)]
    CheckoutFailure(#[from] CheckoutFailure),
    /// Caller supplied a preflight or checkout-root discovery error.
    #[error("{0}")]
    CheckoutRoot(String),
    /// Coverage measurement or aggregate test execution failed.
    #[error(transparent)]
    Coverage(#[from] CoverageError),
    /// Mutation inventory discovery failed.
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
    /// Two `--function` selectors resolved to the same target, file, and function identity.
    #[error("duplicate --function selection {identity} in {file}")]
    DuplicateFunctionSelection {
        /// Workspace-relative source file.
        file: SourcePath,
        /// Resolved qualified function identity.
        identity: FunctionIdentity,
    },
    /// Foundation verification returned an empty list of checks.
    #[error("empty foundation receipt")]
    EmptyFoundationReceipt,
    /// Equivalence-policy replay failed.
    #[error(transparent)]
    Equivalent(#[from] EquivalentError),
    /// Mutation campaign execution failed.
    #[error(transparent)]
    Execution(#[from] ExecutionError),
    /// `--function` file path ended in an empty, `.`, or `..` segment.
    #[error("expected a workspace-relative source file: {requested}")]
    ExpectedWorkspaceRelativeFile {
        /// Caller-supplied path argument.
        requested: String,
    },
    /// Declaration classification or project qualification failed.
    #[error(transparent)]
    Foundation(#[from] FoundationError),
    /// UTF-8 decoding failed for an owned byte buffer.
    #[error(transparent)]
    FromUtf8(#[from] FromUtf8Error),
    /// `git ls-files` failed while resolving proptest regression seed paths.
    #[error("could not list working Rust sources")]
    GitListSourcesFailed,
    /// Two diff paths resolved conflicting function metadata for the same owner key.
    #[error("inconsistent scope for {identity}")]
    InconsistentScope {
        /// Qualified function identity.
        identity: String,
    },
    /// Completed run outcome violated terminal evidence invariants.
    #[error(transparent)]
    InvalidRunOutcome(#[from] RunOutcomeError),
    /// Changed file bytes were not valid UTF-8.
    #[error("{} contains invalid UTF-8", path.display())]
    InvalidUtf8 {
        /// Workspace-relative file path.
        path: PathBuf,
        /// Underlying UTF-8 decoding error.
        #[source]
        source: Utf8Error,
    },
    /// Filesystem or process I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// JSON serialization or deserialization failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Changed `Cargo.toml` path had no parent directory.
    #[error("manifest has no directory")]
    ManifestHasNoDirectory,
    /// Workspace member `manifest_path` had no parent directory.
    #[error("manifest has no parent")]
    ManifestHasNoParent,
    /// Cargo metadata lacked its `target_directory` string.
    #[error("missing Cargo target directory")]
    MissingCargoTargetDirectory,
    /// Workspace member metadata lacked its `manifest_path` string.
    #[error("missing package manifest")]
    MissingPackageManifest,
    /// Package owning a Verus function was absent from Cargo metadata.
    #[error("missing Verus owner package")]
    MissingVerusOwnerPackage,
    /// Working checkout omitted a file referenced by a selected owner.
    #[error("{path} missing in working source")]
    MissingWorkingSource {
        /// Workspace-relative file path.
        path: SourcePath,
    },
    /// Scope source map omitted the decoded text for a selected owner file.
    #[error("missing working source for {path}")]
    MissingWorkingSourceForOwner {
        /// Workspace-relative file path.
        path: SourcePath,
    },
    /// Explicitly requested `--function` file was absent from the captured working tree.
    #[error("{} is missing from the captured working tree", path.display())]
    MissingWorkingTreeFile {
        /// Workspace-relative file path.
        path: PathBuf,
    },
    /// Mutation candidate's original fragment disagreed with the captured file bytes.
    #[error("mutation {id} disagrees with captured bytes {}..{} of {file}", span.start(), span.end())]
    MutationBytesMismatch {
        /// Workspace-relative source path.
        file: SourcePath,
        /// Mutant identifier.
        id: MutantId,
        /// Validated byte span advertised by the mutation candidate.
        span: EditSpan,
    },
    /// Diff selection yielded neither production functions, declarations, nor skipped files.
    #[error("no selected functions or declarations")]
    NoSelectedWork,
    /// Parent nominal-evidence qualification failed.
    #[error(transparent)]
    Nominal(#[from] NominalError),
    /// Comparing nominal bindings between committed and working files failed.
    #[error("failed to compare nominal bindings in {}", path.display())]
    NominalComparisonFailed {
        /// Workspace-relative file path.
        path: PathBuf,
        /// Underlying selection error.
        #[source]
        source: SelectionError,
    },
    /// Workspace source path violated canonical UTF-8 normal-relative rules.
    #[error(transparent)]
    Path(#[from] PathError),
    /// Policy mutation campaign disagreed with whether the owning function is Verus-verified.
    #[error("policy mutation {id} uses campaign {actual} for a {expected} function")]
    PolicyCampaignMismatch {
        /// Campaign reported on the candidate.
        actual: MutationCampaign,
        /// Campaign required by the owning function.
        expected: MutationCampaign,
        /// Mutant identifier.
        id: MutantId,
    },
    /// `.rti-equivalents.toml` changed while mutation verification was disabled.
    #[error("equivalence policy .rti-equivalents.toml changed; rerun with --mutate")]
    PolicyChangedWithoutMutate,
    /// Source file named by a policy mutation was absent from the captured checkout.
    #[error("policy source missing from the captured checkout")]
    PolicySourceMissing,
    /// Source file named by a policy mutation belonged to no matching Cargo target.
    #[error("policy mutation source has no Cargo target")]
    PolicySourceNoTarget,
    /// Result attribution failed due to missing, duplicate, unexpected, or unconfirmed observations.
    #[error("{}", fmt_attribution_failures(failures))]
    ResultAttributionFailed {
        /// Ordered typed attribution failures.
        failures: Vec<AttributionFailure>,
        /// Optional underlying campaign execution error.
        #[source]
        source: Option<Box<ExecutionError>>,
    },
    /// Committed selection's nominal type names differed from the current working tree.
    #[error("selected nominal type names differ in the working tree at {}", path.display())]
    SelectedNominalNamesDiffer {
        /// Workspace-relative file path.
        path: PathBuf,
    },
    /// Committed Rust file was deleted in the current working tree.
    #[error("selected Rust file is absent from the working tree at {}", path.display())]
    SelectedRustFileAbsent {
        /// Workspace-relative file path.
        path: PathBuf,
    },
    /// Deleted committed Rust file was recreated in the current working tree.
    #[error("selected Rust file was restored in the working tree at {}", path.display())]
    SelectedRustFileRestored {
        /// Workspace-relative file path.
        path: PathBuf,
    },
    /// Function or test-module selection failed.
    #[error(transparent)]
    Selection(#[from] SelectionError),
    /// Relative path stripping failed.
    #[error(transparent)]
    StripPrefix(#[from] StripPrefixError),
    /// Cargo metadata targets changed while capturing the working tree.
    #[error("superseded: Cargo targets changed while capturing working source")]
    SupersededCargoTargetsChanged,
    /// Explicitly requested `--function` file did not belong to exactly one Cargo build target.
    #[error("{} belongs to {count} build targets; expected one", path.display())]
    TargetCountMismatch {
        /// Number of build targets owning the file.
        count: usize,
        /// Workspace-relative file path.
        path: PathBuf,
    },
    /// Testable target source path had no parent directory.
    #[error("target source has no parent")]
    TargetSourceHasNoParent,
    /// Testable target source path lay outside its owning package directory.
    #[error("target source lies outside its package")]
    TargetSourceOutsidePackage,
    /// UTF-8 decoding failed for a borrowed byte slice.
    #[error(transparent)]
    Utf8(#[from] Utf8Error),
    /// Attach higher-level report or completion context to an underlying driver error.
    #[error("{context}")]
    WithContext {
        /// Outer diagnostic context.
        context: String,
        /// Underlying failure.
        #[source]
        source: Box<Self>,
    },
    /// Workspace or Cargo target graph resolution failed.
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
}

/// Evaluate one serial or bounded parallel campaign against a captured checkout.
type Evaluate = fn(
    &Checkout,
    &Path,
    &Path,
    &[Challenge],
    Option<NonZeroUsize>,
    &mut Vec<Observation>,
) -> Result<(), ExecutionError>;

/// The three external verification operations used by a foreground run.
#[derive(Clone, Copy, Debug)]
pub struct Verification {
    /// Discover the native mutations in this working tree.
    pub inventory: fn(&Checkout) -> Result<Vec<Candidate>, DiscoveryError>,
    /// Verify declarative changes with the project's tools.
    pub foundation: fn(&Checkout, &Value) -> Result<Vec<String>, FoundationError>,
    /// Run the selected campaign and return its independently recorded observations.
    pub evaluate: Evaluate,
}

/// Error returned when an explicit function selector omits its file path or identity.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, thiserror::Error)]
pub enum FunctionSelectorError {
    /// File path argument was empty.
    #[error("function selector file path cannot be empty")]
    EmptyFile,
    /// Qualified function identity argument was empty.
    #[error("function selector identity cannot be empty")]
    EmptyIdentity,
}

/// One explicit production function selector pairing a non-empty workspace-relative
/// file path with a non-empty qualified identity, preserving original caller spellings.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FunctionSelector<'request> {
    /// Non-empty path relative to the workspace root.
    file: &'request str,
    /// Non-empty qualified identity reported by RTI, including its module and type where applicable.
    identity: &'request str,
}

impl<'request> FunctionSelector<'request> {
    /// Construct a validated function selector preserving the caller's exact spellings.
    ///
    /// # Errors
    ///
    /// Rejects empty `file` or empty `identity` strings (checking `file` first).
    #[inline]
    pub const fn try_new(
        file: &'request str,
        identity: &'request str,
    ) -> Result<Self, FunctionSelectorError> {
        if file.is_empty() {
            return Err(FunctionSelectorError::EmptyFile);
        }
        if identity.is_empty() {
            return Err(FunctionSelectorError::EmptyIdentity);
        }
        Ok(Self { file, identity })
    }

    /// Return the caller-supplied workspace-relative file path.
    #[inline]
    #[must_use]
    pub const fn file(self) -> &'request str {
        self.file
    }

    /// Return the caller-supplied qualified function identity.
    #[inline]
    #[must_use]
    pub const fn identity(self) -> &'request str {
        self.identity
    }
}

/// Non-empty, deduplicated set of explicit production function selectors in canonical `(file, identity)` order.
///
/// Maintains the invariant that `first < item` for every `item` in `rest`.
/// No artificial upper bound is imposed on selector count because a workspace may legitimately
/// batch any number of production functions in one invocation; OS argument limits bound CLI invocations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionSelectors<'request> {
    /// Smallest selector in canonical `(file, identity)` order.
    first: FunctionSelector<'request>,
    /// Remaining strictly greater selectors in canonical `(file, identity)` order.
    rest: BTreeSet<FunctionSelector<'request>>,
}

impl<'request> FunctionSelectors<'request> {
    /// Construct a selector set containing one explicit function selector.
    #[inline]
    #[must_use]
    pub const fn single(selector: FunctionSelector<'request>) -> Self {
        Self {
            first: selector,
            rest: BTreeSet::new(),
        }
    }

    /// Insert another selector, preserving canonical `(file, identity)` order.
    ///
    /// Returns `true` if the selector was newly added, or `false` if an identical
    /// `(file, identity)` selector was already present.
    #[inline]
    pub fn insert(&mut self, selector: FunctionSelector<'request>) -> bool {
        match selector.cmp(&self.first) {
            Ordering::Equal => false,
            Ordering::Less => {
                let previous = mem::replace(&mut self.first, selector);
                self.rest.insert(previous)
            }
            Ordering::Greater => self.rest.insert(selector),
        }
    }

    /// Yield all selected functions in canonical `(file, identity)` order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = FunctionSelector<'request>> + '_ {
        iter::once(self.first).chain(self.rest.iter().copied())
    }

    /// Return the sole selector when this set contains exactly one entry.
    fn as_single(&self) -> Option<FunctionSelector<'request>> {
        self.rest.is_empty().then_some(self.first)
    }
}

/// The request that selects which functions to challenge in the captured working tree.
#[derive(Clone, Debug)]
pub enum Request<'request> {
    /// Every public production function across all workspace library and binary targets.
    AllFunctions,
    /// Git comparison. With no reference, compare HEAD to the working tree.
    Diff(Option<&'request str>),
    /// One or more exact production identities in workspace-relative files.
    Functions(FunctionSelectors<'request>),
}

/// Execution phases and worker settings selected for a foreground run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionMode {
    /// Run isolated per-function LLVM branch coverage, optionally followed by mutation verification.
    Coverage {
        /// Stop evaluating further targets after the first coverage failure.
        fail_fast: bool,
        /// Optional worker limit for parallel coverage evaluation, parallel mutation workers, and Verus solver thread bounds when `then_mutate` is enabled.
        jobs: Option<NonZeroUsize>,
        /// Run mutation verification after coverage passes.
        then_mutate: bool,
    },
    /// Run a fast aggregate pass of selected unit and property tests without coverage or mutation.
    FastTests {
        /// Stop evaluating further targets after the first test failure.
        fail_fast: bool,
        /// Optional worker limit for parallel test execution.
        jobs: Option<NonZeroUsize>,
    },
    /// Run mutation verification without prior coverage measurement.
    MutationOnly {
        /// Optional worker limit bounding parallel mutation workers and per-worker Verus Z3 verification threads.
        jobs: Option<NonZeroUsize>,
    },
}

impl ExecutionMode {
    /// Whether this execution mode includes mutation verification.
    #[inline]
    #[must_use]
    pub const fn runs_mutation(self) -> bool {
        match self {
            Self::Coverage {
                fail_fast: _fail_fast,
                jobs: _jobs,
                then_mutate,
            } => then_mutate,
            Self::FastTests {
                fail_fast: _fail_fast,
                jobs: _jobs,
            } => false,
            Self::MutationOnly { jobs: _jobs } => true,
        }
    }
}

impl Default for ExecutionMode {
    #[inline]
    fn default() -> Self {
        Self::Coverage {
            fail_fast: false,
            jobs: None,
            then_mutate: true,
        }
    }
}

/// Check selected changes against the captured working tree using mutation-only compatibility options.
///
/// A complete run reports [`Status::Passed`] or [`Status::Survived`]. An [`Status::Incomplete`] run
/// can retain confirmed evidence. A [`Status::Superseded`] run discards evidence invalidated by a
/// source edit. Call [`verify_with_options`] with [`ExecutionMode::default()`] to run both coverage
/// and mutation.
#[inline]
#[must_use]
pub fn run(
    reference: Option<&str>,
    root: Result<PathBuf, String>,
    tools: &Verification,
) -> RunReport {
    verify(&Request::Diff(reference), root, tools)
}

/// Verify a Git comparison or named functions using mutation-only compatibility options.
///
/// For coverage + mutation (matching [`ExecutionMode::default()`] and the CLI default) or fast
/// test-only mode, call [`verify_with_options`] directly.
#[inline]
#[must_use]
pub fn verify(
    request: &Request<'_>,
    root: Result<PathBuf, String>,
    tools: &Verification,
) -> RunReport {
    verify_with_options(
        request,
        ExecutionMode::MutationOnly { jobs: None },
        root,
        tools,
    )
}

/// Convert a rendered driver diagnostic into [`NonBlankText`], falling back to a nonblank default.
fn non_blank_diagnostic(message: String, fallback: &'static str) -> NonBlankText {
    #[expect(
        clippy::expect_used,
        reason = "callers pass a non-blank static fallback message"
    )]
    NonBlankText::try_new(message).unwrap_or_else(|_blank| {
        NonBlankText::try_new(fallback.to_owned()).expect("non-blank fallback")
    })
}

/// Verify a requested scope with explicit execution phase selection.
#[inline]
#[must_use]
pub fn verify_with_options(
    request: &Request<'_>,
    mode: ExecutionMode,
    root: Result<PathBuf, String>,
    tools: &Verification,
) -> RunReport {
    let mut report = RunReport::for_request(request);
    if let Err(error) = root
        .map_err(DriverError::CheckoutRoot)
        .and_then(|path| foreground(&path.canonicalize()?, request, mode, tools, &mut report))
    {
        let was_superseded = report.outcome.status() == Status::Superseded;
        report.withdraw_unattested();
        let diagnostic = if let Some(cause) = report.outcome.error() {
            DriverError::WithContext {
                context: cause.to_owned(),
                source: Box::new(error),
            }
        } else {
            error
        };
        let fallback = if was_superseded {
            "superseded: source changed"
        } else {
            "verification failed"
        };
        let message = non_blank_diagnostic(format_error_chain(&diagnostic), fallback);
        if was_superseded {
            report.record_superseded(message);
        } else {
            report.record_incomplete(message);
        }
    }
    report
}

/// Read Cargo's configured targets before admitting a run.
#[expect(
    clippy::absolute_paths,
    reason = "keep subprocess types scoped to the command port"
)]
fn metadata(
    root: &Path,
    run: impl FnOnce(&mut Command) -> Result<std::process::Output, DriverError>,
) -> Result<Value, DriverError> {
    let result = run(Command::new("cargo")
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .current_dir(root))?;
    if !result.status.success() {
        return Err(DriverError::CargoMetadataFailed {
            stderr: String::from_utf8_lossy(&result.stderr).into_owned(),
        });
    }
    Ok(serde_json::from_slice(&result.stdout)?)
}

/// Resolve the build directory from the same Cargo metadata used for source capture.
fn cargo_target(project: &Value) -> Result<&Path, DriverError> {
    project["target_directory"]
        .as_str()
        .map(Path::new)
        .ok_or(DriverError::MissingCargoTargetDirectory)
}

/// Map tracked and newly created Rust sources to their exact Proptest seed locations.
fn regression_paths(root: &Path, project: &Value) -> Result<Vec<PathBuf>, DriverError> {
    let mut sources = BTreeSet::new();
    for package in workspace_member_packages(project)? {
        let manifest = Path::new(
            package["manifest_path"]
                .as_str()
                .ok_or(DriverError::MissingPackageManifest)?,
        );
        let raw_manifest = workspace_relative(root, root, manifest)?;
        let normalized_manifest = normalize_relative(raw_manifest, true, manifest)?;
        let directory = normalized_manifest
            .parent()
            .ok_or(DriverError::ManifestHasNoParent)?
            .to_owned();
        sources.insert((directory.clone(), directory.join("src")));
        for relative_entry in testable_target_sources(root, root, package)? {
            if !relative_entry.starts_with(&directory) {
                return Err(DriverError::TargetSourceOutsidePackage);
            }
            let source = relative_entry
                .parent()
                .ok_or(DriverError::TargetSourceHasNoParent)?;
            sources.insert((directory.clone(), source.to_owned()));
        }
    }
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let listed = git_command(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
        ])
        .args(sources.iter().map(|entry| {
            let source = &entry.1;
            if source.as_os_str().is_empty() {
                Path::new(".")
            } else {
                source
            }
        }))
        .output()?;
    if !listed.status.success() {
        return Err(DriverError::GitListSourcesFailed);
    }
    let paths = str::from_utf8(&listed.stdout)?;
    let rust_sources: BTreeSet<_> = paths
        .split_terminator('\0')
        .map(Path::new)
        .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
        .collect();
    project_regression_paths(sources, &rust_sources)
}

/// Resolve default Proptest paths for the indexed Rust inputs.
fn project_regression_paths(
    sources: BTreeSet<(PathBuf, PathBuf)>,
    rust_sources: &BTreeSet<&Path>,
) -> Result<Vec<PathBuf>, DriverError> {
    let mut seeds = BTreeSet::new();
    for (package, source) in sources {
        let conventional = source == package.join("src");
        if conventional {
            seeds.insert(package.join("proptest-regressions/lib.txt"));
        }
        for path in rust_sources.iter().filter(|path| path.starts_with(&source)) {
            let nearest_root = path
                .ancestors()
                .skip(1)
                .take_while(|parent| parent.starts_with(&package))
                .find(|parent| {
                    rust_sources.contains(parent.join("lib.rs").as_path())
                        || rust_sources.contains(parent.join("main.rs").as_path())
                });
            let seed = if let Some(crate_source) = nearest_root {
                let Some(parent) = crate_source.parent() else {
                    // Proptest uses the sibling of this checkout for a root-level entry.
                    continue;
                };
                parent
                    .join("proptest-regressions")
                    .join(path.strip_prefix(crate_source)?)
                    .with_extension("txt")
            } else if conventional {
                package
                    .join("proptest-regressions")
                    .join(path.strip_prefix(&source)?)
                    .with_extension("txt")
            } else {
                path.with_extension("proptest-regressions")
            };
            seeds.insert(seed);
        }
    }
    Ok(seeds.into_iter().collect())
}

/// In-progress evidence accumulated before a run completes or records an incomplete failure.
#[derive(Default)]
struct PendingEvidence {
    /// Confirmed source-independent foundation checks.
    foundation_checks: Vec<NonBlankText>,
    /// Non-production files skipped cleanly during diff scoping.
    skipped: Vec<SkippedFile>,
    /// Confirmed coverage, mutation, and zero-mutant records.
    verification: VerificationEvidence,
}

impl PendingEvidence {
    /// Freeze accumulated evidence into a [`RetainedEvidence`] container.
    fn into_retained(self) -> RetainedEvidence {
        RetainedEvidence {
            detail: RunEvidence::Verification(self.verification),
            foundation_checks: self.foundation_checks,
            skipped: self.skipped,
        }
    }
}

/// Finalize an incomplete run outcome on tool failure, preserving both `work_err` and any outcome validation error.
fn finalize_incomplete_outcome(
    report: &mut RunReport,
    pending: PendingEvidence,
    work_err: DriverError,
) -> DriverError {
    match RunOutcome::incomplete(None, pending.into_retained()) {
        Ok(incomplete) => {
            report.outcome = incomplete;
            work_err
        }
        Err(outcome_err) => DriverError::WithContext {
            context: format_error_chain(&work_err),
            source: Box::new(DriverError::from(outcome_err)),
        },
    }
}

/// Bind the complete run and its final report to the captured tree using `capture`.
fn foreground_with_capture<F>(
    root: &Path,
    request: &Request<'_>,
    mode: ExecutionMode,
    tools: &Verification,
    report: &mut RunReport,
    capture: F,
) -> Result<(), DriverError>
where
    F: FnOnce(&Path, &Path, &[PathBuf]) -> Result<Checkout, CheckoutFailure>,
{
    let project = metadata(root, |command| Ok(command.output()?))?;
    let target = cargo_target(&project)?;
    let seeds = regression_paths(root, &project)?;
    let checkout = match capture(root, target, &seeds) {
        Ok(checkout) => checkout,
        Err(CheckoutFailure::Superseded(edit)) => {
            let failure = CheckoutFailure::Superseded(edit);
            let message =
                non_blank_diagnostic(format_error_chain(&failure), "superseded: source changed");
            report.record_superseded(message);
            return Ok(());
        }
        Err(failure) => return Err(DriverError::from(failure)),
    };
    report.working_tree = Some(checkout.tree().clone());
    let runs = root.join("target/rti");
    fs::create_dir_all(&runs)?;
    let dir = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(&runs)?
        .keep();
    let journal = Journal::create(&dir, checkout.tree())?;
    report.events = Some(dir.join("events.jsonl"));
    // A final source check is required even on tool failure. A superseding edit
    // invalidates observations collected earlier in the same invocation.
    // Compare the first Cargo metadata with the result observed under checkout supervision.
    let mut pending = PendingEvidence::default();
    let observed = metadata(root, |command| Ok(checkout.run(command, &[])?));
    let targets_changed = observed.as_ref().is_ok_and(|value| value != &project);
    let result = observed
        .and_then(|_| {
            if targets_changed {
                return Err(DriverError::SupersededCargoTargetsChanged);
            }
            checkout.check()?;
            let detail = assess(
                &checkout,
                &project,
                request,
                mode,
                &dir,
                &journal,
                tools,
                report,
                &mut pending,
            )?;
            let retained = RetainedEvidence {
                detail,
                foundation_checks: mem::take(&mut pending.foundation_checks),
                skipped: mem::take(&mut pending.skipped),
            };
            report.outcome = RunOutcome::completed(retained)?;
            Ok(())
        })
        .map_err(|work_err| finalize_incomplete_outcome(report, pending, work_err));
    let attested = checkout.finish_attested();
    let superseded = targets_changed || matches!(attested, Err(CheckoutFailure::Superseded(_)));
    let completed = attested.map_err(DriverError::from);
    if completed.is_err() {
        report.withdraw_unattested();
    }
    let outcome = match (result, completed) {
        (Err(work), Err(finish)) => Err(DriverError::WithContext {
            context: format_error_chain(&finish),
            source: Box::new(work),
        }),
        (work, finish) => finish.and(work),
    };
    if let Err(error) = outcome {
        let message = NonBlankText::try_new(format_error_chain(&error))
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if superseded {
            report.record_superseded(message.clone());
            journal.record(&JournalEvent::SourceSuperseded {
                diagnostic: message,
            })?;
        } else {
            report.record_incomplete(message);
        }
    }
    journal.finish(&serde_json::to_value(&*report)?)?;
    Ok(())
}

/// Bind the complete run and its final report to the captured tree.
fn foreground(
    root: &Path,
    request: &Request<'_>,
    mode: ExecutionMode,
    tools: &Verification,
    report: &mut RunReport,
) -> Result<(), DriverError> {
    foreground_with_capture(
        root,
        request,
        mode,
        tools,
        report,
        Checkout::capture_attested,
    )
}

/// Pair a changed production declaration with its Cargo build target.
struct Owner {
    /// Cargo target that builds the working declaration.
    target: Target,
    /// Selected function, span and independent test scopes.
    function: Function,
}

/// Decode one side of a requested change without silently replacing bytes.
fn source<'source>(
    path: &Path,
    bytes: Option<&'source [u8]>,
) -> Result<Option<&'source str>, DriverError> {
    bytes
        .map(str::from_utf8)
        .transpose()
        .map_err(|source| DriverError::InvalidUtf8 {
            path: path.to_path_buf(),
            source,
        })
}

/// Check whether a workspace member package enables Verus verification in Cargo metadata.
fn package_verifies(project: &Value, package_name: &PackageName) -> Result<bool, DriverError> {
    let package = workspace_member_packages(project)?
        .into_iter()
        .find(|package| package["name"].as_str() == Some(package_name.as_inner()))
        .ok_or(DriverError::MissingVerusOwnerPackage)?;
    Ok(foundation::verifier_enabled(package)?)
}

/// Ghost declarations require both a local Verus owner and an actual package verification.
fn verifies_functions(
    project: &Value,
    target: &Target,
    path: &Path,
    functions: &[Function],
) -> Result<bool, DriverError> {
    if !functions
        .iter()
        .any(|function| function.verus && function.file.as_path() == path)
    {
        return Ok(false);
    }
    package_verifies(project, &target.package)
}

/// Functions and declarations selected by the diff, with each owner's captured source.
struct Scope {
    /// Working production functions reached by the selected source or test changes.
    owners: Vec<Owner>,
    /// Changed files that also require foundation checks, preserving external test provenance.
    declarations: Vec<QualifiedDeclaration>,
    /// Changed non-production files skipped cleanly during diff scoping.
    skipped: Vec<SkippedFile>,
    /// Working bytes, decoded once per owner file and shared by both validation stages.
    sources: BTreeMap<SourcePath, String>,
}

/// Decode the selected Rust source and confirm its nominal bindings against the working file.
fn checked_rust_source(change: &Change) -> Result<Option<&str>, DriverError> {
    let selected = source(&change.path, change.content.after())?;
    if change.content.after() == change.working.as_deref() {
        return Ok(selected);
    }
    let original = selected.ok_or_else(|| DriverError::SelectedRustFileRestored {
        path: change.path.clone(),
    })?;
    let working = source(&change.path, change.working.as_deref())?.ok_or_else(|| {
        DriverError::SelectedRustFileAbsent {
            path: change.path.clone(),
        }
    })?;
    let same = selection::same_nominal_names(original, working).map_err(|source| {
        DriverError::NominalComparisonFailed {
            path: change.path.clone(),
            source,
        }
    })?;
    if !same {
        return Err(DriverError::SelectedNominalNamesDiffer {
            path: change.path.clone(),
        });
    }
    Ok(selected)
}

/// Resolve every production function (public and private) across all workspace library and binary targets.
fn all_functions_scope(checkout: &Checkout, project: &Value) -> Result<Scope, DriverError> {
    let root = checkout.root();
    let targets = all_production_targets_at(root, project, &|path| {
        checkout
            .working_file(path)
            .map_err(WorkspaceError::source_read)
    })?;
    let mut by_identity = BTreeMap::new();
    let mut sources = BTreeMap::new();
    for target in targets {
        let relative = SourcePath::try_from_path(target.source().file().strip_prefix(root)?)?;
        let functions =
            selection::all_functions_in_source(root, relative.as_path(), &target, &|path| {
                checkout
                    .working_file(path)
                    .map_err(SelectionError::source_read)
            })?;
        if functions.is_empty() {
            continue;
        }
        if let Entry::Vacant(entry) = sources.entry(relative.clone()) {
            let bytes = checkout.working_file(relative.as_path())?.ok_or_else(|| {
                DriverError::MissingWorkingSource {
                    path: relative.clone(),
                }
            })?;
            let _source = entry.insert(String::from_utf8(bytes)?);
        }
        for function in functions {
            add_owner(&mut by_identity, &target, function)?;
        }
    }
    Ok(Scope {
        owners: by_identity.into_values().collect(),
        declarations: Vec::new(),
        skipped: Vec::new(),
        sources,
    })
}

/// Resolve one or more explicit functions into one canonical scope and keep attested source bytes.
fn named_scope(
    checkout: &Checkout,
    project: &Value,
    selectors: &FunctionSelectors<'_>,
) -> Result<Scope, DriverError> {
    let mut by_identity: BTreeMap<OwnerKey, Owner> = BTreeMap::new();
    let mut sources: BTreeMap<SourcePath, String> = BTreeMap::new();
    let mut targets_by_file: BTreeMap<PathBuf, Target> = BTreeMap::new();
    for selector in selectors.iter() {
        let requested = selector.file();
        if matches!(requested.rsplit('/').next(), Some("" | "." | "..")) {
            return Err(DriverError::ExpectedWorkspaceRelativeFile {
                requested: requested.to_owned(),
            });
        }
        let requested_file = Path::new(requested);
        let normalized = requested_file
            .strip_prefix(".")
            .unwrap_or(requested_file)
            .components()
            .collect::<PathBuf>();
        let mut pending_source = None;
        let target = match targets_by_file.entry(normalized.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let file = normalized.as_path();
                let bytes = checkout.working_file(file)?.ok_or_else(|| {
                    DriverError::MissingWorkingTreeFile {
                        path: file.to_path_buf(),
                    }
                })?;
                let targets =
                    selection::source_targets_at(checkout.root(), file, project, &|path| {
                        checkout
                            .working_file(path)
                            .map_err(WorkspaceError::source_read)
                    })?;
                let [target]: [Target; 1] = targets.try_into().map_err(|found: Vec<Target>| {
                    DriverError::TargetCountMismatch {
                        count: found.len(),
                        path: file.to_path_buf(),
                    }
                })?;
                pending_source = Some(String::from_utf8(bytes)?);
                entry.insert(target)
            }
        };
        let function = selection::named_function(
            checkout.root(),
            normalized.as_path(),
            target,
            selector.identity(),
            &|path| {
                checkout
                    .working_file(path)
                    .map_err(SelectionError::source_read)
            },
        )?;
        if let Some(text) = pending_source {
            let _inserted = sources.insert(function.file.clone(), text);
        }
        let key = OwnerKey {
            target: target.key(),
            file: function.file.clone(),
            identity: function.identity.clone(),
        };
        match by_identity.entry(key) {
            Entry::Occupied(_) => {
                return Err(DriverError::DuplicateFunctionSelection {
                    file: function.file,
                    identity: function.identity,
                });
            }
            Entry::Vacant(entry) => {
                let _inserted = entry.insert(Owner {
                    target: target.clone(),
                    function,
                });
            }
        }
    }
    Ok(Scope {
        owners: by_identity.into_values().collect(),
        declarations: Vec::new(),
        skipped: Vec::new(),
        sources,
    })
}

/// Classify a changed non-Rust file as a foundation declaration or a skippable auxiliary file.
fn classify_non_rust_change(
    path: &Path,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    declarations: &mut Vec<PathBuf>,
    skipped: &mut Vec<SkippedFile>,
) -> Result<(), DriverError> {
    let strict_config = matches!(
        path.to_str(),
        Some("clippy.toml" | "Cargo.lock" | "rust-toolchain.toml")
    );
    let (Ok(before_text), Ok(after_text)) = (source(path, before), source(path, after)) else {
        if strict_config || foundation::classify(path, None, Some("")).is_ok() {
            let _before = source(path, before)?;
            let _after = source(path, after)?;
        }
        skipped.push(SkippedFile {
            path: path.to_owned(),
            reason: SkipReason::AuxiliaryNonRustFile,
        });
        return Ok(());
    };
    match foundation::classify(path, before_text, after_text) {
        Ok(()) => declarations.push(path.to_owned()),
        Err(error) if strict_config => return Err(error.into()),
        Err(_) => skipped.push(SkippedFile {
            path: path.to_owned(),
            reason: SkipReason::AuxiliaryNonRustFile,
        }),
    }
    Ok(())
}

/// Resolve the unique Cargo target owning `path`, or record a skippable non-production Rust source.
fn resolve_rust_target(
    root: &Path,
    path: &Path,
    comparison: &Comparison<'_>,
    project: &Value,
    skipped: &mut Vec<SkippedFile>,
) -> Result<Option<Target>, DriverError> {
    let targets = match selection::source_targets_at(root, path, project, &|file| {
        comparison
            .working(file)
            .map_err(WorkspaceError::source_read)
    }) {
        Ok(targets) => targets,
        Err(target_error) if target_error.is_unclaimed_target() => {
            if let Some(reason) = non_production_rust_reason(root, path, project, &|file| {
                comparison
                    .working(file)
                    .map_err(WorkspaceError::source_read)
            })? {
                skipped.push(SkippedFile {
                    path: path.to_owned(),
                    reason: SkipReason::NonProduction(reason),
                });
                return Ok(None);
            }
            return Err(target_error.into());
        }
        Err(target_error) => return Err(target_error.into()),
    };
    let count = targets.len();
    let Ok([target]) = <[Target; 1]>::try_from(targets) else {
        return Err(DriverError::AmbiguousTargetIdentity {
            count,
            path: path.to_path_buf(),
        });
    };
    Ok(Some(target))
}

/// Resolve each executable, then qualify any remaining syntax in the diff.
#[expect(
    clippy::type_complexity,
    reason = "injectable owner-insertion hook preserves add_owner without a new type alias"
)]
fn scope_with(
    root: &Path,
    comparison: &Comparison<'_>,
    project: &Value,
    working: &impl Fn(&Path) -> Result<Option<Vec<u8>>, CheckoutError>,
    insert_owner: fn(&mut BTreeMap<OwnerKey, Owner>, &Target, Function) -> Result<(), DriverError>,
) -> Result<Scope, DriverError> {
    let changes = comparison.changes();
    let mut by_identity = BTreeMap::new();
    let mut declaration_paths = Vec::new();
    let mut external_tests = BTreeSet::new();
    let mut skipped = Vec::new();
    let mut unresolved = Vec::new();
    for change in changes {
        let path = &change.path;
        if path == Path::new(".rti-equivalents.toml") {
            continue;
        }
        if path.file_name().is_some_and(|name| name == "Cargo.toml") {
            if is_non_workspace_manifest(root, path, project)? {
                skipped.push(SkippedFile {
                    path: path.clone(),
                    reason: SkipReason::NonWorkspaceCargoManifest,
                });
            }
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "rs") {
            classify_non_rust_change(
                path,
                change.content.before(),
                change.content.after(),
                &mut declaration_paths,
                &mut skipped,
            )?;
            continue;
        }
        let target = match resolve_rust_target(root, path, comparison, project, &mut skipped) {
            Ok(Some(target)) => target,
            Ok(None) => continue,
            Err(target_error) => {
                let _checked = checked_rust_source(change)?;
                return Err(target_error);
            }
        };
        if target.owner().is_some() {
            let _inserted = external_tests.insert(path.clone());
        }
        let before = source(&change.path, change.content.before())?;
        let after = checked_rust_source(change)?;
        let result = selection::select_source(
            root,
            path,
            &target,
            &|file| comparison.before(file).map_err(SelectionError::source_read),
            &|file| comparison.after(file).map_err(SelectionError::source_read),
            &|file| working(file).map_err(SelectionError::source_read),
        )?;
        if result.declarations_changed || result.functions.is_empty() {
            let verified = verifies_functions(project, &target, path, &result.functions)?;
            // Strip only specifically admitted deleted orphan suites when zero
            // production owners are selected; preserve production item order,
            // excluded modules, surviving suites, and location-sensitive macros.
            // Raw baseline and postimage remain paired whenever stripping is
            // inapplicable or declined so foundation qualification fails closed.
            // Both inline modules and external test files share the same exact
            // suite-key matching so surviving sibling edits still fail closed.
            let (old, new) = declaration_inputs(before, after, &result, &target);
            unresolved.push(PendingDeclaration {
                verified,
                path,
                directory: target.module_dir().strip_prefix(root)?.to_owned(),
                before: old,
                after: new,
                all_functions_selected: result.all_functions_selected,
            });
        }
        for function in result.functions {
            insert_owner(&mut by_identity, &target, function)?;
        }
    }
    let owners: Vec<_> = by_identity.into_values().collect();
    let sources = load_owner_sources(&owners, working)?;
    qualify_declarations(unresolved, &sources, &mut declaration_paths)?;
    qualify_manifests(root, changes, project, &owners, &mut declaration_paths)?;
    let declarations = tag_declarations(declaration_paths, &external_tests);
    Ok(Scope {
        owners,
        declarations,
        skipped,
        sources,
    })
}

/// One changed Rust source file awaiting declaration qualification.
struct PendingDeclaration<'source> {
    /// Whether the selected package verifies this file with Verus.
    verified: bool,
    /// Workspace-relative path of the changed Rust source file.
    path: &'source PathBuf,
    /// Cargo-resolved directory in which external child modules live.
    directory: PathBuf,
    /// Declaration projection before the change, absent for newly added files.
    before: Option<String>,
    /// Declaration projection after the change.
    after: Option<String>,
    /// Whether every executable function in the file was selected.
    all_functions_selected: bool,
}

/// Qualify changed declarations bottom-up so new multi-hop module routers reach selected owners.
fn qualify_declarations(
    unresolved: Vec<PendingDeclaration<'_>>,
    sources: &BTreeMap<SourcePath, String>,
    declarations: &mut Vec<PathBuf>,
) -> Result<(), DriverError> {
    let selected: Vec<&Path> = sources.keys().map(SourcePath::as_path).collect();
    let unresolved_paths: Vec<PathBuf> =
        unresolved.iter().map(|entry| entry.path.clone()).collect();
    let mut routed = selected.clone();
    let passes = unresolved.len();
    let mut pending = unresolved;
    let mut last_errors = Vec::new();
    for _ in 0..passes {
        let mut remaining = Vec::new();
        let mut errors = Vec::new();
        for entry in pending {
            match foundation::classify_source(
                entry.path,
                &entry.directory,
                entry.before.as_deref(),
                entry.after.as_deref(),
                &selected,
                &routed,
                entry.all_functions_selected,
                entry.verified,
            ) {
                Ok(mounted) => {
                    if entry.before.is_none() && mounted {
                        routed.push(entry.path.as_path());
                    }
                }
                Err(reason) => {
                    errors.push((entry.path.as_path(), entry.directory.clone(), reason));
                    remaining.push(entry);
                }
            }
        }
        pending = remaining;
        last_errors = errors;
    }
    let failure_idx = last_errors
        .iter()
        .position(|candidate| {
            !last_errors
                .iter()
                .any(|other| other.0 != candidate.0 && other.0.starts_with(&candidate.1))
        })
        .or_else(|| (!last_errors.is_empty()).then_some(0));
    if let Some(index) = failure_idx {
        return Err(last_errors.swap_remove(index).2.into());
    }
    declarations.extend(unresolved_paths);
    Ok(())
}

/// Bind new manifest targets to changed functions in the package owning that manifest.
fn qualify_manifests(
    root: &Path,
    changes: &[Change],
    project: &Value,
    owners: &[Owner],
    declarations: &mut Vec<PathBuf>,
) -> Result<(), DriverError> {
    for change in changes.iter().filter(|change| {
        change
            .path
            .file_name()
            .is_some_and(|name| name == "Cargo.toml")
    }) {
        if is_non_workspace_manifest(root, &change.path, project)? {
            continue;
        }
        let parent = change
            .path
            .parent()
            .ok_or(DriverError::ManifestHasNoDirectory)?;
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        let expected_manifest = normalize_relative(&change.path, true, &change.path)?;
        let package = workspace_member_packages(project)?
            .into_iter()
            .find(|entry| {
                entry["manifest_path"]
                    .as_str()
                    .map(Path::new)
                    .and_then(|declared| {
                        workspace_relative(root, &canonical, declared)
                            .and_then(|relative| normalize_relative(relative, true, declared))
                            .ok()
                    })
                    .as_deref()
                    == Some(expected_manifest.as_path())
            })
            .and_then(|entry| entry["name"].as_str());
        let in_package: Vec<_> = owners
            .iter()
            .filter(|owner| Some(owner.target.package.as_inner().as_str()) == package)
            .filter_map(|owner| owner.function.file.as_path().strip_prefix(parent).ok())
            .collect();
        foundation::classify_manifest(
            source(&change.path, change.content.before())?,
            source(&change.path, change.content.after())?,
            &in_package,
        )?;
        declarations.push(change.path.clone());
    }
    Ok(())
}

/// One Cargo target and source-level identity from the working checkout.
#[derive(Clone, Debug, Eq, PartialEq)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "preserve (target, file, identity) field order for deterministic JSON scope reports"
)]
struct OwnerKey {
    /// Owning Cargo target identity `(package, kind, name)`.
    target: TargetKey,
    /// Workspace-relative source file.
    file: SourcePath,
    /// Source-level qualified function identity.
    identity: FunctionIdentity,
}

#[expect(
    clippy::missing_trait_methods,
    reason = "standard Ord default methods delegate directly to cmp"
)]
impl Ord for OwnerKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.target
            .cmp(&other.target)
            .then_with(|| self.file.as_path().cmp(other.file.as_path()))
            .then_with(|| self.identity.cmp(&other.identity))
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "standard PartialOrd default methods delegate directly to partial_cmp"
)]
impl PartialOrd for OwnerKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Bind test-only and production edits to the same working declaration.
fn add_owner(
    owners: &mut BTreeMap<OwnerKey, Owner>,
    target: &Target,
    function: Function,
) -> Result<(), DriverError> {
    let identity = OwnerKey {
        target: target.key(),
        file: function.file.clone(),
        identity: function.identity.clone(),
    };
    match owners.entry(identity) {
        Entry::Occupied(entry) => {
            if entry.get().function != function {
                return Err(DriverError::InconsistentScope {
                    identity: function.identity.as_inner().to_owned(),
                });
            }
        }
        Entry::Vacant(entry) => {
            entry.insert(Owner {
                target: target.clone(),
                function,
            });
        }
    }
    Ok(())
}

impl Owner {
    /// Compile the suites for this candidate with the selected Cargo target and pre-resolved external prefixes.
    fn challenge(
        &self,
        candidate: &Candidate,
        verus_verified: bool,
        external: ExternalTestTargets,
        collisions: Option<&selection::TargetExternalCollisions>,
    ) -> Result<Challenge, DriverError> {
        let is_lib = self.target.kind != TargetKind::Bin;
        let mut external_unit_prefixes = BTreeSet::new();
        let mut external_property_prefixes = BTreeSet::new();
        for client in self.function.suites.clients() {
            external_unit_prefixes.extend(coverage::allowed_external_prefixes(
                client.unit(),
                client.external_shorthand(),
                collisions,
                SuiteClass::Unit,
            )?);
            external_property_prefixes.extend(coverage::allowed_external_prefixes(
                client.property(),
                client.external_shorthand(),
                collisions,
                SuiteClass::Property,
            )?);
        }
        Ok(Challenge {
            candidate: candidate.clone(),
            external_property: is_lib
                .then(|| external.property())
                .flatten()
                .map(|_| ExternalSuiteScope::new(external_property_prefixes)),
            external_unit: is_lib
                .then(|| external.unit())
                .flatten()
                .map(|_| ExternalSuiteScope::new(external_unit_prefixes)),
            target_name: self.target.name.clone(),
            target_kind: self.target.kind,
            unit_prefixes: self.function.suites.unit_prefixes(),
            property_prefixes: self.function.suites.property_prefixes(),
            verus_verified,
        })
    }

    /// Include the production owner and its independent test scopes in the run report.
    fn describe(&self) -> ScopeEntry {
        ScopeEntry {
            file: self.function.file.clone(),
            function: self.function.identity.clone(),
            name: self.function.name.clone(),
            package: self.target.package.clone(),
            property_prefixes: self.function.suites.property_prefixes(),
            target: self.target.name.clone(),
            unit_prefixes: self.function.suites.unit_prefixes(),
        }
    }
}

/// Selection and required evidence for one mutation.
struct Planned {
    /// Mutation and the executable test scopes.
    challenge: Challenge,
    /// Production function that owns this mutation.
    function: FunctionIdentity,
    /// A newly asserted equivalence must reproduce its specific lint.
    requires_lint: bool,
}

/// Planned mutations alongside selected functions that yielded no viable mutation sites.
struct MutationPlan {
    /// Selected mutations keyed by candidate ID.
    plan: BTreeMap<MutantId, Planned>,
    /// Selected functions whose spans yielded zero viable mutation sites.
    zero_mutants: Vec<ZeroMutantFunction>,
}

/// Attach each native mutation to its unique changed function in the actual checkout.
fn challenges(
    scope: &Scope,
    project: &Value,
    candidates: &[Candidate],
    changes: &[Change],
    shorthand_table: &selection::ExternalShorthandTable,
) -> Result<MutationPlan, DriverError> {
    let working_files: BTreeMap<_, _> = changes
        .iter()
        .map(|change| (change.path.as_path(), change.working.as_deref()))
        .chain(
            scope
                .sources
                .iter()
                .map(|(path, source)| (path.as_path(), Some(source.as_bytes()))),
        )
        .collect();
    let edits = candidates
        .iter()
        .map(|candidate| {
            let span = *candidate.substitution.span();
            if let Some(working) = working_files.get(candidate.file.as_path())
                && working.and_then(|bytes| bytes.get(span.range()))
                    != Some(candidate.substitution.original().as_bytes())
            {
                return Err(DriverError::MutationBytesMismatch {
                    file: candidate.file.clone(),
                    id: candidate.id.clone(),
                    span,
                });
            }
            Ok((candidate, span))
        })
        .collect::<Result<Vec<_>, DriverError>>()?;
    let mut plan = BTreeMap::new();
    let mut zero_mutants = Vec::new();
    for owner in &scope.owners {
        let function = &owner.function;
        let verus_verified = function.verus && package_verifies(project, &owner.target.package)?;
        let external = if owner.target.kind == TargetKind::Bin {
            ExternalTestTargets::default()
        } else {
            external_test_targets(project, &owner.target.package)?
        };
        let campaign = if function.verus {
            MutationCampaign::Exec
        } else {
            MutationCampaign::Rust
        };
        let expected = (&owner.target.package, &function.file, campaign);
        let mut found = false;
        let collisions = shorthand_table.get(&owner.target.key());
        for (candidate, _) in edits.iter().copied().filter(|&(candidate, edit)| {
            (&candidate.package, &candidate.file, candidate.campaign) == expected
                && contains_edit(function.span, edit)
        }) {
            let item = Planned {
                challenge: owner.challenge(candidate, verus_verified, external, collisions)?,
                function: function.identity.clone(),
                requires_lint: false,
            };
            if plan.insert(candidate.id.clone(), item).is_some() {
                return Err(DriverError::AmbiguousFunctionOwnership {
                    id: candidate.id.clone(),
                });
            }
            found = true;
        }
        if !found {
            zero_mutants.push(ZeroMutantFunction::no_viable_sites(
                function.file.clone(),
                function.identity.clone(),
            ));
        }
    }
    Ok(MutationPlan { plan, zero_mutants })
}

/// Resolve a mutation explicitly selected by a change to the equivalence policy.
fn policy_owner(
    checkout: &Checkout,
    project: &Value,
    candidate: &Candidate,
) -> Result<Owner, DriverError> {
    let root = checkout.root();
    let read = |path: &Path| checkout.working_file(path);
    let targets = selection::source_targets_at(root, candidate.file.as_path(), project, &|path| {
        checkout
            .working_file(path)
            .map_err(WorkspaceError::source_read)
    })?;
    let mut matching = targets
        .into_iter()
        .filter(|target| target.package == candidate.package);
    let target = matching.next().ok_or(DriverError::PolicySourceNoTarget)?;
    if matching.next().is_some() {
        return Err(DriverError::AmbiguousPolicyTargets {
            id: candidate.id.clone(),
        });
    }
    let bytes = read(candidate.file.as_path())?.ok_or(DriverError::PolicySourceMissing)?;
    let working = str::from_utf8(&bytes)?;
    let function = selection::resolve_edit_at(
        root,
        candidate.file.as_path(),
        &target,
        working,
        *candidate.substitution.span(),
        &|path| read(path).map_err(SelectionError::source_read),
    )?;
    let campaign = if function.verus {
        MutationCampaign::Exec
    } else {
        MutationCampaign::Rust
    };
    if candidate.campaign != campaign {
        return Err(DriverError::PolicyCampaignMismatch {
            actual: candidate.campaign,
            expected: campaign,
            id: candidate.id.clone(),
        });
    }
    Ok(Owner { target, function })
}

/// Replay every changed equivalence claim on the current working source.
#[expect(
    clippy::too_many_arguments,
    reason = "policy replay binds checkout, policy diff, metadata, inventory, shorthand collisions, plan, scope, and journal"
)]
fn include_policy(
    checkout: &Checkout,
    change: &Change,
    project: &Value,
    inventory: &[Candidate],
    shorthand_table: &mut selection::ExternalShorthandTable,
    plan: &mut BTreeMap<MutantId, Planned>,
    scope: &mut Vec<ScopeEntry>,
    journal: &Journal,
) -> Result<(), DriverError> {
    use crate::equivalent;

    let claims: Vec<equivalent::PolicyCase> = equivalent::changed_at(
        checkout,
        source(&change.path, change.content.before())?,
        source(&change.path, change.content.after())?,
        inventory,
    )?;
    let mut selected = Vec::new();
    let mut required = Vec::new();
    for claim in &claims {
        let candidate = &claim.candidate;
        selected.push(&candidate.id);
        if claim.expects_lint {
            required.push(&candidate.id);
        }
        match plan.entry(candidate.id.clone()) {
            Entry::Occupied(mut entry) => {
                entry.get_mut().requires_lint = claim.expects_lint;
            }
            Entry::Vacant(entry) => {
                let owner = policy_owner(checkout, project, candidate)?;
                let verus_verified =
                    owner.function.verus && package_verifies(project, &owner.target.package)?;
                let external = if owner.target.kind == TargetKind::Bin {
                    ExternalTestTargets::default()
                } else {
                    external_test_targets(project, &owner.target.package)?
                };
                let description = owner.describe();
                if !scope.contains(&description) {
                    scope.push(description);
                }
                let target_key = owner.target.key();
                if !shorthand_table.contains_key(&target_key) {
                    let selected_files = BTreeSet::from([owner.function.file.clone()]);
                    let target_keys = BTreeSet::from([target_key.clone()]);
                    let extra = target_collisions_for_keys(
                        checkout,
                        project,
                        &target_keys,
                        &selected_files,
                    )?;
                    shorthand_table.extend(extra);
                }
                let fallback_incomplete = selection::TargetExternalCollisions {
                    completeness: selection::InventoryCompleteness::IncompleteAll,
                    ..selection::TargetExternalCollisions::default()
                };
                let collisions = shorthand_table
                    .get(&target_key)
                    .or_else(|| external.has_any().then_some(&fallback_incomplete));
                entry.insert(Planned {
                    challenge: owner.challenge(candidate, verus_verified, external, collisions)?,
                    function: owner.function.identity,
                    requires_lint: claim.expects_lint,
                });
            }
        }
    }
    journal.record(&JournalEvent::activity(
        "policy_mutations_selected",
        None,
        json!({"mutants":selected,"requires_named_lint":required}),
    )?)?;
    Ok(())
}

vstd::prelude::verus! {
    /// Cardinality of the observations received for one planned mutant.
    #[derive(Clone, Copy)]
    enum Observations {
        /// No observation has arrived.
        Missing,
        /// Exactly one observation can be attributed to the mutant.
        One,
        /// Conflicting or repeated observations invalidate this mutant's result.
        Multiple,
    }

    impl Observations {
        /// Count the next observation without overflow or a second stored witness.
        const fn observe(self) -> (next: Self)
            ensures
                !(next is Missing),
                (next is One) == (self is Missing),
        {
            match self {
                Self::Missing => Self::One,
                Self::One | Self::Multiple => Self::Multiple,
            }
        }

        /// A row can be published if and only if exactly one observation was received for its ID.
        const fn unique(self) -> (publish: bool)
            ensures publish == (self is One),
        {
            match self {
                Self::One => true,
                Self::Missing | Self::Multiple => false,
            }
        }
    }
}

/// Compute 1-based line and column for a UTF-8 byte offset within `source`.
fn byte_offset_location(source: &str, offset: usize) -> Option<SourceLocation> {
    let prefix = source.get(..offset)?;
    let line = NonZeroUsize::MIN.checked_add(prefix.matches('\n').count())?;
    let line_tail = prefix.rsplit('\n').next().unwrap_or(prefix);
    let column = NonZeroUsize::MIN.checked_add(line_tail.chars().count())?;
    Some(SourceLocation { column, line })
}

/// Build the typed report row for one corroborated mutant observation.
fn format_mutant_row(
    item: &Planned,
    observation: Observation,
    sources: &BTreeMap<SourcePath, String>,
) -> MutantReport {
    let candidate = &item.challenge.candidate;
    let location = sources
        .get(&candidate.file)
        .and_then(|text| byte_offset_location(text, *candidate.substitution.span().start()));
    MutantReport {
        detail: observation.detail,
        evidence: observation.evidence,
        file: candidate.file.clone(),
        function: item.function.clone(),
        id: observation.id,
        location,
        original: candidate.substitution.original().clone(),
        replacement: candidate.substitution.replacement().clone(),
    }
}

/// Publish only observations attributable to a mutation in this run.
fn results(
    pending: BTreeMap<MutantId, Planned>,
    observations: Vec<Observation>,
    sources: &BTreeMap<SourcePath, String>,
    completion: Result<(), ExecutionError>,
    mutants: &mut Vec<MutantReport>,
) -> Result<(), DriverError> {
    use crate::CheckEvidence;

    let mut attribution: BTreeMap<_, _> = pending
        .into_iter()
        .map(|(id, item)| (id, (item, Observations::Missing)))
        .collect();
    let mut failures = Vec::new();
    for observation in &observations {
        let id = &observation.id;
        if let Some(slot) = attribution.get_mut(id) {
            slot.1 = slot.1.observe();
        } else {
            failures.push(AttributionFailure::Unexpected(id.clone()));
        }
    }
    let mut missing = Vec::new();
    attribution.retain(|id, slot| {
        match slot.1 {
            Observations::Multiple => failures.push(AttributionFailure::Duplicate(id.clone())),
            Observations::Missing if completion.is_ok() => missing.push(id.clone()),
            Observations::Missing | Observations::One => {}
        }
        slot.1.unique()
    });
    if !missing.is_empty() {
        failures.push(AttributionFailure::Missing(missing));
    }
    let mut unconfirmed_claims = Vec::new();
    for observation in observations {
        let id = &observation.id;
        let Some((item, _)) = attribution.remove(id) else {
            continue;
        };
        if item.requires_lint {
            use crate::{PropertyOutcome, UnitOutcome};
            match observation.evidence {
                CheckEvidence::EquivalentByLint => {}
                CheckEvidence::Suites(UnitOutcome::Killed, _)
                | CheckEvidence::Suites(_, PropertyOutcome::Killed) => {
                    failures.push(AttributionFailure::PolicyContradictedByTest(id.clone()));
                }
                CheckEvidence::Proof | CheckEvidence::Structure => {
                    failures.push(AttributionFailure::PolicyRejectedBeforeTests(id.clone()));
                }
                CheckEvidence::Open | CheckEvidence::Suites(..) => {
                    unconfirmed_claims.push(observation.id.clone());
                }
            }
        }
        if !is_valid_mutant_witness(observation.evidence, &observation.detail) {
            failures.push(AttributionFailure::InvalidWitness(observation.id));
            continue;
        }
        mutants.push(format_mutant_row(&item, observation, sources));
    }
    if !unconfirmed_claims.is_empty() {
        failures.push(AttributionFailure::PolicyLintMissing(unconfirmed_claims));
    }
    if !failures.is_empty() {
        return Err(DriverError::ResultAttributionFailed {
            failures,
            source: completion.err().map(Box::new),
        });
    }
    completion?;
    Ok(())
}

/// Bind introduced names in already-existing Rust sources to the selected Git parent.
fn nominal_check(
    checkout: &Checkout,
    comparison: &Comparison<'_>,
    declarations: &[QualifiedDeclaration],
    journal: &Journal,
    project: &Value,
) -> Result<Option<String>, DriverError> {
    use crate::nominal;
    use alloc::collections::BTreeSet;
    let mut names = BTreeSet::new();
    for change in comparison.changes() {
        // External `#[cfg(test)]` files carry only test-local items and never
        // introduce production nominal bindings in the crate namespace.
        if change.path.extension().is_none_or(|ext| ext != "rs")
            || !declarations
                .iter()
                .any(|decl| decl.path == change.path && !decl.external_test)
        {
            continue;
        }
        let (Some(before), Some(after)) = (
            source(&change.path, change.content.before())?,
            source(&change.path, change.content.after())?,
        ) else {
            continue;
        };
        names.extend(selection::introduced_nominals(before, after)?);
    }
    if names.is_empty() {
        return Ok(None);
    }
    let left = comparison.left_endpoint();
    journal.record(&JournalEvent::activity(
        "nominal_parent_requested",
        None,
        json!({"left_endpoint":left,"names":names}),
    )?)?;
    Ok(nominal::qualify(checkout, left, &names, project)?)
}

/// Project every owner in `scope` to a `TargetItem` using pre-resolved external test targets.
fn build_target_items<'scope>(
    scope: &'scope Scope,
    external_by_package: &'scope BTreeMap<&'scope PackageName, ExternalTestTargets>,
) -> Result<Vec<TargetItem<'scope>>, DriverError> {
    scope
        .owners
        .iter()
        .map(|owner| {
            let source = scope.sources.get(&owner.function.file).ok_or_else(|| {
                DriverError::MissingWorkingSourceForOwner {
                    path: owner.function.file.clone(),
                }
            })?;
            let external = (owner.target.kind != TargetKind::Bin)
                .then(|| external_by_package.get(&owner.target.package))
                .flatten();
            Ok(TargetItem {
                external_targets: external.copied().unwrap_or_default(),
                file: &owner.function.file,
                identity: &owner.function.identity,
                package: &owner.target.package,
                source: source.as_str(),
                span: owner.function.span,
                suites: &owner.function.suites,
                target_kind: owner.target.kind,
                target_name: &owner.target.name,
            })
        })
        .collect::<Result<Vec<_>, DriverError>>()
}

/// Collect active external `[[test]]` targets for every non-binary package represented in `scope`.
fn package_external_tests<'scope>(
    project: &Value,
    scope: &'scope Scope,
) -> Result<BTreeMap<&'scope PackageName, ExternalTestTargets>, DriverError> {
    let mut external_by_package: BTreeMap<&'scope PackageName, ExternalTestTargets> =
        BTreeMap::new();
    for owner in &scope.owners {
        if owner.target.kind != TargetKind::Bin {
            let pkg = &owner.target.package;
            if let Entry::Vacant(entry) = external_by_package.entry(pkg) {
                let targets = external_test_targets(project, pkg)?;
                let _inserted = entry.insert(targets);
            }
        }
    }
    Ok(external_by_package)
}

/// Compute per-target shorthand and canonical-prefix collisions for a specific set of target keys.
fn target_collisions_for_keys(
    checkout: &Checkout,
    project: &Value,
    target_keys: &BTreeSet<TargetKey>,
    selected_files: &BTreeSet<SourcePath>,
) -> Result<selection::ExternalShorthandTable, DriverError> {
    if target_keys.is_empty() {
        return Ok(selection::ExternalShorthandTable::new());
    }
    let root = checkout.root();
    let targets = all_production_targets_at(root, project, &|path| {
        checkout
            .working_file(path)
            .map_err(WorkspaceError::source_read)
    })?;
    let relevant: Vec<_> = targets
        .into_iter()
        .filter(|target| target_keys.contains(&target.key()))
        .collect();
    Ok(selection::external_shorthand_table(
        root,
        &relevant,
        selected_files,
        &|path| {
            checkout
                .working_file(path)
                .map_err(SelectionError::source_read)
        },
    )?)
}

/// Compute per-target shorthand and canonical-prefix collisions across every target in `scope`.
fn external_shorthand_collisions(
    checkout: &Checkout,
    project: &Value,
    scope: &Scope,
) -> Result<selection::ExternalShorthandTable, DriverError> {
    let target_keys: BTreeSet<TargetKey> = scope
        .owners
        .iter()
        .map(|owner| owner.target.key())
        .collect();
    let selected_files: BTreeSet<SourcePath> = scope
        .owners
        .iter()
        .map(|owner| owner.function.file.clone())
        .collect();
    target_collisions_for_keys(checkout, project, &target_keys, &selected_files)
}

/// Execute isolated per-function coverage for every owner in `scope`.
fn run_coverage(
    checkout: &Checkout,
    project: &Value,
    scope: &Scope,
    jobs: Option<NonZeroUsize>,
    fail_fast: bool,
    journal: &Journal,
) -> Result<coverage::Summary, DriverError> {
    let external_by_package = package_external_tests(project, scope)?;
    let shorthand_table = external_shorthand_collisions(checkout, project, scope)?;
    let items = build_target_items(scope, &external_by_package)?;
    Ok(coverage::run(
        checkout,
        cargo_target(project)?,
        Some(project),
        &items,
        &shorthand_table,
        jobs,
        fail_fast,
        journal,
    )?)
}

/// Execute a fast aggregate pass of selected unit and property tests without coverage or mutation.
fn run_tests_only(
    checkout: &Checkout,
    project: &Value,
    scope: &Scope,
    jobs: Option<NonZeroUsize>,
    fail_fast: bool,
    journal: &Journal,
) -> Result<TestsReport, DriverError> {
    let external_by_package = package_external_tests(project, scope)?;
    let shorthand_table = external_shorthand_collisions(checkout, project, scope)?;
    let items = build_target_items(scope, &external_by_package)?;
    Ok(coverage::run_tests(
        checkout,
        cargo_target(project)?,
        Some(project),
        &items,
        &shorthand_table,
        jobs,
        fail_fast,
        journal,
    )?)
}

/// Plan and evaluate mutations for the resolved scope, handling zero-mutant functions cleanly.
#[expect(
    clippy::too_many_arguments,
    reason = "mutation orchestration binds checkout, metadata, scope, policy change, run dir, journal, tools, scope entries, and pending evidence"
)]
fn run_mutations(
    checkout: &Checkout,
    project: &Value,
    scope: &Scope,
    changes: &[Change],
    policy_change: Option<&Change>,
    jobs: Option<NonZeroUsize>,
    dir: &Path,
    journal: &Journal,
    tools: &Verification,
    report_scope: &mut Vec<ScopeEntry>,
    verification: &mut VerificationEvidence,
) -> Result<(), DriverError> {
    let inventory = (tools.inventory)(checkout)?;
    let mut shorthand_table = external_shorthand_collisions(checkout, project, scope)?;
    let MutationPlan {
        mut plan,
        zero_mutants,
    } = challenges(scope, project, &inventory, changes, &shorthand_table)?;
    if !zero_mutants.is_empty() {
        verification.zero_mutant_functions = zero_mutants;
        journal.record(&JournalEvent::activity(
            "zero_mutant_functions",
            None,
            serde_json::to_value(&verification.zero_mutant_functions)?,
        )?)?;
    }
    if let Some(change) = policy_change {
        include_policy(
            checkout,
            change,
            project,
            &inventory,
            &mut shorthand_table,
            &mut plan,
            report_scope,
            journal,
        )?;
    }
    if plan.is_empty() {
        return Ok(());
    }
    let selected: Vec<_> = plan.values().map(|item| item.challenge.clone()).collect();
    let mut sources = scope.sources.clone();
    for item in &selected {
        let file = &item.candidate.file;
        if let Entry::Vacant(entry) = sources.entry(file.clone())
            && let Some(bytes) = checkout.working_file(file.as_path())?
            && let Ok(text) = String::from_utf8(bytes)
        {
            let _inserted = entry.insert(text);
        }
    }
    let mut observations = Vec::new();
    let completion = (tools.evaluate)(
        checkout,
        cargo_target(project)?,
        dir,
        &selected,
        jobs,
        &mut observations,
    );
    results(
        plan,
        observations,
        &sources,
        completion,
        &mut verification.mutants,
    )
}

/// Record the `scope_selected` event payload in the run journal.
#[expect(
    clippy::indexing_slicing,
    reason = "populate named keys on the journal payload created in this function"
)]
fn record_selected_scope(
    journal: &Journal,
    report: &RunReport,
    skipped: &[SkippedFile],
    declarations: &[QualifiedDeclaration],
    nominal: Option<&str>,
) -> Result<(), DriverError> {
    let mut selected_scope = json!({"functions": &report.scope, "declarations": declarations});
    if !skipped.is_empty() {
        selected_scope["skipped"] = serde_json::to_value(skipped)?;
    }
    if let Some(explicit) = report.scope_request.as_ref() {
        selected_scope["request"] = serde_json::to_value(explicit)?;
    }
    if let Some(description) = nominal {
        selected_scope["nominal_check"] = json!(description);
    }
    journal.record(&JournalEvent::activity(
        "scope_selected",
        None,
        selected_scope,
    )?)?;
    Ok(())
}

/// Validate and record source-independent foundation checks for changed declarations before updating `pending`.
#[expect(
    clippy::single_call_fn,
    reason = "keep foundation check recording separate from assess orchestration"
)]
fn record_foundation_checks(
    checkout: &Checkout,
    project: &Value,
    nominal: Option<String>,
    journal: &Journal,
    tools: &Verification,
    pending: &mut PendingEvidence,
) -> Result<(), DriverError> {
    let mut checks = (tools.foundation)(checkout, project)?;
    if checks.is_empty() {
        return Err(DriverError::EmptyFoundationReceipt);
    }
    checks.extend(nominal);
    let validated = checks
        .into_iter()
        .map(|name| {
            NonBlankText::try_new(name)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut iter = validated.iter().cloned();
    let first = iter.next().ok_or(DriverError::EmptyFoundationReceipt)?;
    let rest = iter.collect();
    journal.record(&JournalEvent::FoundationPassed { first, rest })?;
    pending.foundation_checks = validated;
    checkout.check()?;
    Ok(())
}

/// Execute baseline and scoped challenges, leaving recovery and terminal publication to the caller.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow request selectors cleanly without ref patterns"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "orchestration binds captured checkout, Cargo metadata, request, options, run dir, journal, tools, report, and pending evidence"
)]
fn assess(
    checkout: &Checkout,
    project: &Value,
    request: &Request<'_>,
    mode: ExecutionMode,
    dir: &Path,
    journal: &Journal,
    tools: &Verification,
    report: &mut RunReport,
    pending: &mut PendingEvidence,
) -> Result<RunEvidence, DriverError> {
    let root = checkout.root();
    let comparison;
    let (mut scope, changes, parent) = match request {
        Request::AllFunctions => (all_functions_scope(checkout, project)?, [].as_slice(), None),
        Request::Diff(reference) => {
            comparison = checkout.comparison(*reference)?;
            (
                scope(root, &comparison, project)?,
                comparison.changes(),
                Some(&comparison),
            )
        }
        Request::Functions(selectors) => (
            named_scope(checkout, project, selectors)?,
            [].as_slice(),
            None,
        ),
    };
    report.scope = scope.owners.iter().map(Owner::describe).collect();
    pending.skipped = mem::take(&mut scope.skipped);
    let nominal = parent
        .map(|prior| nominal_check(checkout, prior, &scope.declarations, journal, project))
        .transpose()?
        .flatten();
    record_selected_scope(
        journal,
        report,
        &pending.skipped,
        &scope.declarations,
        nominal.as_deref(),
    )?;
    if !scope.declarations.is_empty() {
        record_foundation_checks(checkout, project, nominal, journal, tools, pending)?;
    }
    let policy_change = changes
        .iter()
        .find(|change| change.path == Path::new(".rti-equivalents.toml"));
    if policy_change.is_some() && !mode.runs_mutation() {
        return Err(DriverError::PolicyChangedWithoutMutate);
    }
    if scope.owners.is_empty() && policy_change.is_none() {
        if scope.declarations.is_empty() && pending.skipped.is_empty() {
            return Err(DriverError::NoSelectedWork);
        }
        return Ok(RunEvidence::Verification(mem::take(
            &mut pending.verification,
        )));
    }
    let mutation_jobs = match mode {
        ExecutionMode::FastTests { fail_fast, jobs } => {
            let summary = run_tests_only(checkout, project, &scope, jobs, fail_fast, journal)?;
            return Ok(RunEvidence::FastTests(summary));
        }
        ExecutionMode::Coverage {
            fail_fast,
            jobs,
            then_mutate,
        } => {
            let summary = run_coverage(checkout, project, &scope, jobs, fail_fast, journal)?;
            pending.verification.coverage = Some(summary.rows);
            if !then_mutate || !summary.all_passed {
                return Ok(RunEvidence::Verification(mem::take(
                    &mut pending.verification,
                )));
            }
            jobs
        }
        ExecutionMode::MutationOnly { jobs } => jobs,
    };
    run_mutations(
        checkout,
        project,
        &scope,
        changes,
        policy_change,
        mutation_jobs,
        dir,
        journal,
        tools,
        &mut report.scope,
        &mut pending.verification,
    )?;
    Ok(RunEvidence::Verification(mem::take(
        &mut pending.verification,
    )))
}

/// Resolve each executable and declaration in a Git diff using the captured working checkout.
fn scope(root: &Path, comparison: &Comparison<'_>, project: &Value) -> Result<Scope, DriverError> {
    scope_with(
        root,
        comparison,
        project,
        &|file| comparison.working(file),
        add_owner,
    )
}

/// Decode each selected owner's working source bytes once, failing closed on missing or invalid UTF-8.
fn load_owner_sources(
    owners: &[Owner],
    working: &impl Fn(&Path) -> Result<Option<Vec<u8>>, CheckoutError>,
) -> Result<BTreeMap<SourcePath, String>, DriverError> {
    let mut sources = BTreeMap::new();
    for owner in owners {
        let file = &owner.function.file;
        if let Entry::Vacant(entry) = sources.entry(file.clone()) {
            let bytes = working(file.as_path())?
                .ok_or_else(|| DriverError::MissingWorkingSource { path: file.clone() })?;
            let _source = entry.insert(String::from_utf8(bytes)?);
        }
    }
    Ok(sources)
}

/// Pair each qualified declaration path with whether diff scoping resolved it as an external test file.
fn tag_declarations(
    paths: Vec<PathBuf>,
    external_tests: &BTreeSet<PathBuf>,
) -> Vec<QualifiedDeclaration> {
    paths
        .into_iter()
        .map(|path| QualifiedDeclaration {
            external_test: external_tests.contains(&path),
            path,
        })
        .collect()
}

/// Report whether a token stream invokes `line!` or `column!`.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "only group and line/column macro tokens affect source-position sensitivity"
)]
fn contains_line_or_column_macro(stream: proc_macro2::TokenStream) -> bool {
    use proc_macro2::{Spacing, TokenTree};
    use verus_syn::ext::IdentExt as _;

    let mut tokens = stream.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Group(group) => {
                if contains_line_or_column_macro(group.stream()) {
                    return true;
                }
            }
            TokenTree::Ident(ident)
                if matches!(ident.unraw().to_string().as_str(), "line" | "column")
                    && tokens
                        .next_if(|next| {
                            matches!(
                                next,
                                TokenTree::Punct(mark)
                                    if mark.as_char() == '!' && mark.spacing() == Spacing::Alone
                            )
                        })
                        .is_some()
                    && matches!(tokens.peek(), Some(TokenTree::Group(_))) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Collect active inline `#[cfg(test)]` suite container keys (with empty owner) present in `items`.
#[expect(
    clippy::pattern_type_mismatch,
    clippy::wildcard_enum_match_arm,
    reason = "inspect active module and Verus wrapper items while ignoring excluded modules"
)]
fn collect_test_containers(
    items: &[verus_syn::Item],
    module: &[String],
    out: &mut BTreeSet<SuiteKey>,
) {
    use crate::foundation::is_verus_wrapper;
    use crate::workspace::graph::is_test_module;
    use verus_syn::Item;
    use verus_syn::ext::IdentExt as _;

    for item in items {
        match item {
            Item::Mod(mod_item) if is_test_module(mod_item) => {
                if mod_item.content.is_some() {
                    let _inserted = out.insert(SuiteKey::new(
                        module.to_vec(),
                        mod_item.ident.unraw().to_string(),
                        Vec::new(),
                    ));
                }
            }
            Item::Mod(mod_item) if !selection::is_excluded_item(&mod_item.attrs) => {
                if let Some((_, contents)) = &mod_item.content {
                    let mut nested = module.to_vec();
                    nested.push(mod_item.ident.unraw().to_string());
                    collect_test_containers(contents, &nested, out);
                }
            }
            Item::Macro(mac) if is_verus_wrapper(mac) => {
                if let Ok(inner) = verus_syn::parse2::<verus_syn::File>(mac.mac.tokens.clone()) {
                    collect_test_containers(&inner.items, module, out);
                }
            }
            _ => {}
        }
    }
}

/// Strip only specifically admitted deleted orphan submodules from one test container's items.
fn strip_suite_children(
    items: Vec<verus_syn::Item>,
    module: &[String],
    class: &str,
    owner: &[String],
    deleted: &BTreeSet<SuiteKey>,
) -> (Vec<verus_syn::Item>, bool) {
    use core::mem;
    use verus_syn::Item;
    use verus_syn::ext::IdentExt as _;

    let mut kept = Vec::with_capacity(items.len());
    let mut removed_any = false;
    for item in items {
        if let Item::Mod(mut sub) = item {
            if let Some(&mut (_, ref mut contents)) = sub.content.as_mut() {
                let mut child_owner = owner.to_vec();
                child_owner.push(sub.ident.unraw().to_string());
                if deleted.contains(&SuiteKey::new(
                    module.to_vec(),
                    class.to_owned(),
                    child_owner.clone(),
                )) {
                    removed_any = true;
                    continue;
                }
                let (kept_sub, sub_removed) =
                    strip_suite_children(mem::take(contents), module, class, &child_owner, deleted);
                if sub_removed && kept_sub.is_empty() {
                    removed_any = true;
                    continue;
                }
                *contents = kept_sub;
            }
            kept.push(Item::Mod(sub));
        } else {
            kept.push(item);
        }
    }
    (kept, removed_any)
}

/// Strip only admitted deleted orphan suites from active production items, preserving order and excluded modules.
#[expect(
    clippy::pattern_type_mismatch,
    clippy::wildcard_enum_match_arm,
    reason = "mutate active AST items in place while leaving excluded modules and non-Verus macros untouched"
)]
fn strip_production_items(
    items: Vec<verus_syn::Item>,
    module: &[String],
    deleted: &BTreeSet<SuiteKey>,
    retained_containers: &BTreeSet<SuiteKey>,
) -> Vec<verus_syn::Item> {
    use crate::foundation::is_verus_wrapper;
    use crate::workspace::graph::is_test_module;
    use core::mem;
    use quote::ToTokens as _;
    use verus_syn::Item;
    use verus_syn::ext::IdentExt as _;

    let mut kept = Vec::with_capacity(items.len());
    for mut item in items {
        match &mut item {
            Item::Mod(mod_item) if is_test_module(mod_item) => {
                let class = mod_item.ident.unraw().to_string();
                if let Some((_, contents)) = &mut mod_item.content {
                    let container = SuiteKey::new(module.to_vec(), class.clone(), Vec::new());
                    if deleted.contains(&container) {
                        continue;
                    }
                    let (kept_sub, _) =
                        strip_suite_children(mem::take(contents), module, &class, &[], deleted);
                    if kept_sub.is_empty() && !retained_containers.contains(&container) {
                        continue;
                    }
                    *contents = kept_sub;
                }
            }
            Item::Mod(mod_item) if !selection::is_excluded_item(&mod_item.attrs) => {
                if let Some((_, contents)) = &mut mod_item.content {
                    let mut nested = module.to_vec();
                    nested.push(mod_item.ident.unraw().to_string());
                    *contents = strip_production_items(
                        mem::take(contents),
                        &nested,
                        deleted,
                        retained_containers,
                    );
                }
            }
            Item::Macro(mac) if is_verus_wrapper(mac) => {
                if let Ok(mut inner) = verus_syn::parse2::<verus_syn::File>(mac.mac.tokens.clone())
                {
                    inner.items =
                        strip_production_items(inner.items, module, deleted, retained_containers);
                    mac.mac.tokens = inner.to_token_stream();
                }
            }
            _ => {}
        }
        kept.push(item);
    }
    kept
}

/// Strip specifically admitted deleted orphan suites from `before`, declining if `line!`/`column!` appear.
fn strip_admitted_orphans(
    before: &str,
    after: &str,
    target: &Target,
    deleted: &BTreeSet<SuiteKey>,
) -> Option<String> {
    use crate::parser::parse_file;
    use quote::ToTokens as _;

    let mut before_file = parse_file(before).ok()?;
    let after_file = parse_file(after).ok()?;
    let source_module = target.source().module();
    if let Some(owner) = target.owner() {
        let mut module = owner.module().to_vec();
        let mut segments = source_module.iter().skip(module.len());
        let class = segments.find(|segment| {
            if matches!(segment.as_str(), "tests" | "proptests") {
                true
            } else {
                module.push((*segment).clone());
                false
            }
        })?;
        let owner_prefix: Vec<String> = segments.cloned().collect();
        let (kept, _) =
            strip_suite_children(before_file.items, &module, class, &owner_prefix, deleted);
        before_file.items = kept;
    } else {
        let mut retained_containers = BTreeSet::new();
        collect_test_containers(&after_file.items, source_module, &mut retained_containers);
        before_file.items = strip_production_items(
            before_file.items,
            source_module,
            deleted,
            &retained_containers,
        );
    }
    let tokens = before_file.to_token_stream();
    if contains_line_or_column_macro(tokens.clone()) {
        return None;
    }
    Some(before_file.shebang.as_ref().map_or_else(
        || tokens.to_string(),
        |shebang| format!("{shebang}\n{tokens}"),
    ))
}

/// Select the declaration comparison pair for a changed Rust source file.
fn declaration_inputs(
    before: Option<&str>,
    after: Option<&str>,
    result: &selection::Selection,
    target: &Target,
) -> (Option<String>, Option<String>) {
    if !result.functions.is_empty() {
        (
            before.map(|_| result.declarations_before.clone()),
            after.map(|_| result.declarations_after.clone()),
        )
    } else if !result.deleted_orphaned_suites.is_empty()
        && let Some(stripped) = before.zip(after).and_then(|(old, new)| {
            strip_admitted_orphans(old, new, target, &result.deleted_orphaned_suites)
        })
    {
        (Some(stripped), after.map(str::to_owned))
    } else {
        (before.map(str::to_owned), after.map(str::to_owned))
    }
}

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests {
    mod function_selector {
        mod try_new {
            use super::super::super::{FunctionSelector, FunctionSelectorError};

            #[test]
            fn rejects_empty_file() {
                assert_eq!(
                    FunctionSelector::try_new("", "alpha"),
                    Err(FunctionSelectorError::EmptyFile)
                );
            }

            #[test]
            fn rejects_empty_identity() {
                assert_eq!(
                    FunctionSelector::try_new("src/lib.rs", ""),
                    Err(FunctionSelectorError::EmptyIdentity)
                );
            }

            #[test]
            fn prefers_empty_file_when_both_components_are_empty() {
                assert_eq!(
                    FunctionSelector::try_new("", ""),
                    Err(FunctionSelectorError::EmptyFile)
                );
            }

            #[test]
            fn accepts_single_byte_minimum_length_components() {
                let result = FunctionSelector::try_new("a", "b");
                assert_eq!(
                    result.map(|sel| (sel.file(), sel.identity())),
                    Ok(("a", "b"))
                );
            }

            #[test]
            fn accepts_non_empty_file_and_identity() {
                let result = FunctionSelector::try_new("./src//lib.rs", "Policy < R >::check");
                assert_eq!(
                    result.map(|sel| (sel.file(), sel.identity())),
                    Ok(("./src//lib.rs", "Policy < R >::check"))
                );
            }
        }

        mod file {
            #![expect(clippy::expect_used, reason = "valid test fixture selector")]
            use super::super::super::FunctionSelector;

            #[test]
            fn returns_original_file_spelling() {
                let selector =
                    FunctionSelector::try_new("./src//lib.rs", "alpha").expect("valid selector");
                assert_eq!(selector.file(), "./src//lib.rs");
            }
        }

        mod identity {
            #![expect(clippy::expect_used, reason = "valid test fixture selector")]
            use super::super::super::FunctionSelector;

            #[test]
            fn returns_original_identity_spelling() {
                let selector = FunctionSelector::try_new("src/lib.rs", "Policy < R >::check")
                    .expect("valid selector");
                assert_eq!(selector.identity(), "Policy < R >::check");
            }
        }
    }

    mod function_selectors {
        mod single {
            #![expect(clippy::expect_used, reason = "valid test fixture selector")]
            use super::super::super::{FunctionSelector, FunctionSelectors};

            #[test]
            fn constructs_a_singleton_selector_set() {
                let selector =
                    FunctionSelector::try_new("src/lib.rs", "alpha").expect("valid selector");
                let set = FunctionSelectors::single(selector);
                assert_eq!(set.iter().collect::<Vec<_>>(), vec![selector]);
            }
        }

        mod insert {
            #![expect(clippy::expect_used, reason = "valid test fixture selectors")]
            use super::super::super::{FunctionSelector, FunctionSelectors};

            #[test]
            fn rejects_duplicate_matching_first() {
                let selector =
                    FunctionSelector::try_new("src/lib.rs", "alpha").expect("valid selector");
                let mut set = FunctionSelectors::single(selector);
                assert!(!set.insert(selector));
                assert_eq!(set.iter().collect::<Vec<_>>(), vec![selector]);
            }

            #[test]
            fn inserts_smaller_selector_ahead_of_first() {
                let high = FunctionSelector::try_new("src/lib.rs", "beta").expect("valid selector");
                let low = FunctionSelector::try_new("src/lib.rs", "alpha").expect("valid selector");
                let mut set = FunctionSelectors::single(high);
                assert!(set.insert(low));
                assert_eq!(set.iter().collect::<Vec<_>>(), vec![low, high]);
            }

            #[test]
            fn inserts_greater_selector_into_rest() {
                let low = FunctionSelector::try_new("src/a.rs", "alpha").expect("valid selector");
                let high = FunctionSelector::try_new("src/b.rs", "beta").expect("valid selector");
                let mut set = FunctionSelectors::single(low);
                assert!(set.insert(high));
                assert_eq!(set.iter().collect::<Vec<_>>(), vec![low, high]);
            }

            #[test]
            fn rejects_duplicate_already_in_rest() {
                let low = FunctionSelector::try_new("src/a.rs", "alpha").expect("valid selector");
                let high = FunctionSelector::try_new("src/b.rs", "beta").expect("valid selector");
                let mut set = FunctionSelectors::single(low);
                let _seeded = set.insert(high);
                assert!(!set.insert(high));
                assert_eq!(set.iter().collect::<Vec<_>>(), vec![low, high]);
            }
        }

        mod iter {
            #![expect(clippy::expect_used, reason = "valid test fixture selectors")]
            use super::super::super::{FunctionSelector, FunctionSelectors};

            #[test]
            fn yields_selectors_in_canonical_file_then_identity_order() {
                let first = FunctionSelector::try_new("src/a.rs", "zeta").expect("valid selector");
                let second =
                    FunctionSelector::try_new("src/b.rs", "alpha").expect("valid selector");
                let third = FunctionSelector::try_new("src/b.rs", "beta").expect("valid selector");
                let mut set = FunctionSelectors::single(third);
                let _added_first = set.insert(first);
                let _added_second = set.insert(second);
                assert_eq!(set.iter().collect::<Vec<_>>(), vec![first, second, third]);
            }
        }
    }

    mod execution_mode {
        mod default {
            use super::super::super::ExecutionMode;

            #[test]
            fn defaults_to_coverage_then_mutation() {
                assert_eq!(
                    ExecutionMode::default(),
                    ExecutionMode::Coverage {
                        fail_fast: false,
                        jobs: None,
                        then_mutate: true,
                    }
                );
            }
        }

        mod runs_mutation {
            use super::super::super::ExecutionMode;
            use core::num::NonZeroUsize;

            #[test]
            fn reflects_whether_mutation_verification_is_enabled() {
                let jobs = NonZeroUsize::new(2);
                assert!(ExecutionMode::MutationOnly { jobs }.runs_mutation());
                assert!(
                    ExecutionMode::Coverage {
                        fail_fast: true,
                        jobs,
                        then_mutate: true,
                    }
                    .runs_mutation()
                );
                assert!(
                    !ExecutionMode::Coverage {
                        fail_fast: false,
                        jobs,
                        then_mutate: false,
                    }
                    .runs_mutation()
                );
                assert!(
                    !ExecutionMode::FastTests {
                        fail_fast: true,
                        jobs,
                    }
                    .runs_mutation()
                );
            }
        }
    }

    mod verify_with_options {
        #![expect(
            clippy::expect_used,
            reason = "test assertions construct valid fixture selectors"
        )]
        use super::super::{
            ExecutionMode, FunctionSelector, FunctionSelectors, Request, ScopeFunctionRequest,
            ScopeRequest, Status, Verification, verify_with_options,
        };
        use crate::execution::ExecutionError;
        use std::io;

        #[test]
        fn tags_all_functions_and_diff_and_function_requests() {
            let tools = Verification {
                inventory: |_| Ok(Vec::new()),
                foundation: |_, _| Ok(Vec::new()),
                evaluate: |_, _, _, _, _, _| Err(ExecutionError::Io(io::Error::other("unused"))),
            };
            let all_rep = verify_with_options(
                &Request::AllFunctions,
                ExecutionMode::Coverage {
                    fail_fast: false,
                    jobs: None,
                    then_mutate: false,
                },
                Err("missing repo".to_owned()),
                &tools,
            );
            assert_eq!(all_rep.outcome.status(), Status::Incomplete);
            assert_eq!(all_rep.outcome.error(), Some("missing repo"));
            assert_eq!(all_rep.scope_request, Some(ScopeRequest::AllFunctions));

            let blank_rep = verify_with_options(
                &Request::AllFunctions,
                ExecutionMode::default(),
                Err("   ".to_owned()),
                &tools,
            );
            assert_eq!(blank_rep.outcome.status(), Status::Incomplete);
            assert_eq!(blank_rep.outcome.error(), Some("verification failed"));

            let missing_dir = tempfile::tempdir()
                .expect("scratch dir")
                .path()
                .join("missing");
            let missing_rep = verify_with_options(
                &Request::AllFunctions,
                ExecutionMode::default(),
                Ok(missing_dir),
                &tools,
            );
            assert_eq!(missing_rep.outcome.status(), Status::Incomplete);
            assert!(missing_rep.outcome.error().is_some());

            let diff_rep = verify_with_options(
                &Request::Diff(Some("HEAD")),
                ExecutionMode::default(),
                Err("missing repo".to_owned()),
                &tools,
            );
            assert_eq!(diff_rep.selection, "HEAD");

            let fn_rep = verify_with_options(
                &Request::Functions(FunctionSelectors::single(
                    FunctionSelector::try_new("src/lib.rs", "demo").expect("valid selector"),
                )),
                ExecutionMode::default(),
                Err("missing repo".to_owned()),
                &tools,
            );
            assert_eq!(fn_rep.selection, "demo in src/lib.rs");
            assert_eq!(
                fn_rep.scope_request,
                Some(ScopeRequest::Function {
                    file: "src/lib.rs".to_owned(),
                    function: "demo".to_owned(),
                })
            );

            let mut batch = FunctionSelectors::single(
                FunctionSelector::try_new("src/lib.rs", "beta").expect("valid selector"),
            );
            assert!(batch.insert(
                FunctionSelector::try_new("src/alpha.rs", "alpha::run").expect("valid selector")
            ));
            let batch_rep = verify_with_options(
                &Request::Functions(batch),
                ExecutionMode::default(),
                Err("missing repo".to_owned()),
                &tools,
            );
            assert_eq!(
                batch_rep.selection,
                "alpha::run in src/alpha.rs, beta in src/lib.rs"
            );
            assert_eq!(
                batch_rep.scope_request,
                Some(ScopeRequest::Functions {
                    functions: vec![
                        ScopeFunctionRequest {
                            file: "src/alpha.rs".to_owned(),
                            function: "alpha::run".to_owned(),
                        },
                        ScopeFunctionRequest {
                            file: "src/lib.rs".to_owned(),
                            function: "beta".to_owned(),
                        },
                    ],
                })
            );
        }

        #[test]
        fn batches_multiple_named_functions_across_modes_and_targets()
        -> super::super::test_support::TestResult {
            super::super::test_support::batched_named_functions()
        }

        #[test]
        fn forwards_jobs_option_to_mutation_evaluator() -> super::super::test_support::TestResult {
            super::super::test_support::jobs_forwarded_to_evaluate()
        }

        #[test]
        fn preserves_superseded_status_when_journal_recording_fails()
        -> super::super::test_support::TestResult {
            super::super::test_support::superseded_with_failed_journal_via_verify_with_options(
                "unit",
            )
        }

        #[test]
        fn runs_fast_aggregate_test_mode_end_to_end() -> super::super::test_support::TestResult {
            super::super::test_support::fast_aggregate_test_mode()
        }

        #[test]
        fn enforces_attestation_out_dir_freshness_and_external_prefixes()
        -> super::super::test_support::TestResult {
            super::super::test_support::fast_mode_attestation_and_external_guards()
        }

        #[test]
        fn enforces_bin_depfile_mixed_cache_and_scoped_external_guards()
        -> super::super::test_support::TestResult {
            super::super::test_support::round3_regression_guards()
        }

        #[test]
        #[expect(
            clippy::expect_used,
            reason = "valid fixture keys must construct cleanly"
        )]
        fn orders_bin_targets_ahead_of_lib_targets_regardless_of_file_path() {
            use super::super::OwnerKey;
            use crate::selection::FunctionIdentity;
            use crate::workspace::{PackageName, SourcePath, TargetKey, TargetKind, TargetName};

            let pkg = PackageName::try_new(String::from("demo")).expect("pkg");
            let bin_key = OwnerKey {
                target: TargetKey::new(
                    pkg.clone(),
                    TargetKind::Bin,
                    TargetName::try_new(String::from("demo")).expect("bin"),
                ),
                file: SourcePath::try_new(String::from("src/main.rs")).expect("main"),
                identity: FunctionIdentity::try_new(String::from("run")).expect("id"),
            };
            let lib_key = OwnerKey {
                target: TargetKey::new(
                    pkg,
                    TargetKind::Lib,
                    TargetName::try_new(String::from("demo")).expect("lib"),
                ),
                file: SourcePath::try_new(String::from("src/lib.rs")).expect("lib"),
                identity: FunctionIdentity::try_new(String::from("alpha")).expect("id"),
            };
            assert!(bin_key < lib_key);
        }

        #[test]
        fn records_superseded_status_on_capture_time_supersession_and_propagates_io_errors()
        -> super::super::test_support::TestResult {
            use super::super::test_support::ensure_ok;
            use super::super::tests::run::{DEFAULT_MANIFEST, arrange_git_repo};
            use super::super::{
                CheckoutFailure, ExecutionMode, FoundationError, Request, RunReport, Status,
                Verification, foreground_with_capture,
            };
            use crate::execution::ExecutionError;
            use std::io;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> i32 { 1 }\n")],
                &[("src/lib.rs", b"pub fn alpha() -> i32 { 2 }\n")],
            )?;
            let tools = Verification {
                inventory: |_| Ok(Vec::new()),
                foundation: |_, _| Err(FoundationError::runner(io::Error::other("unused"))),
                evaluate: |_, _, _, _, _, _| Err(ExecutionError::Io(io::Error::other("unused"))),
            };
            let request = Request::Diff(None);
            let mut report = RunReport::for_request(&request);
            foreground_with_capture(
                &root,
                &request,
                ExecutionMode::MutationOnly { jobs: None },
                &tools,
                &mut report,
                |_, _, _| Err(CheckoutFailure::Superseded("concurrent edit".to_owned())),
            )?;
            ensure_ok(
                report.outcome.status() == Status::Superseded
                    && report.outcome.evidence().is_none()
                    && report.working_tree.is_none()
                    && report.events.is_none()
                    && report
                        .outcome
                        .error()
                        .is_some_and(|msg| msg.contains("concurrent edit")),
                format!("unexpected capture-time superseded report: {report:?}"),
            )?;

            let mut io_report = RunReport::for_request(&request);
            let io_err = foreground_with_capture(
                &root,
                &request,
                ExecutionMode::MutationOnly { jobs: None },
                &tools,
                &mut io_report,
                |_, _, _| Err(CheckoutFailure::Incomplete("capture io boom".to_owned())),
            );
            ensure_ok(
                io_err.is_err() && io_report.outcome.status() == Status::Incomplete,
                format!("expected non-superseded capture failure, got {io_err:?}"),
            )
        }

        #[test]
        fn preserves_skipped_files_and_wraps_work_error_when_incomplete_outcome_validation_fails() {
            use super::super::{
                DriverError, MutantReport, PendingEvidence, Request, RunReport, SkipReason,
                SkippedFile, Status, finalize_incomplete_outcome,
            };
            use crate::mutation::MutantId;
            use crate::selection::FunctionIdentity;
            use crate::workspace::SourcePath;
            use crate::{CheckEvidence, NonBlankText, format_error_chain};
            use std::path::PathBuf;

            let skipped = vec![SkippedFile {
                path: PathBuf::from("README.md"),
                reason: SkipReason::AuxiliaryNonRustFile,
            }];
            let check = NonBlankText::try_new("cargo check".to_owned()).expect("check");
            let mut valid_pending = PendingEvidence::default();
            valid_pending.foundation_checks.push(check.clone());
            valid_pending.skipped.clone_from(&skipped);
            let mut report = RunReport::for_request(&Request::Diff(None));
            let returned = finalize_incomplete_outcome(
                &mut report,
                valid_pending,
                DriverError::NoSelectedWork,
            );
            assert!(matches!(returned, DriverError::NoSelectedWork));
            assert_eq!(report.outcome.status(), Status::Incomplete);
            let retained = report.outcome.evidence().expect("retained evidence");
            assert_eq!(retained.skipped, skipped);
            assert_eq!(retained.foundation_checks, vec![check]);

            let duplicate = MutantReport {
                detail: serde_json::json!("verus rejected"),
                evidence: CheckEvidence::Proof,
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("path"),
                function: FunctionIdentity::try_new("pkg::f".to_owned()).expect("fn"),
                id: MutantId::try_new("m-1".to_owned()).expect("id"),
                location: None,
                original: ">".to_owned(),
                replacement: ">=".to_owned(),
            };
            let mut invalid_pending = PendingEvidence::default();
            invalid_pending.verification.mutants = vec![duplicate.clone(), duplicate];
            let mut invalid_report = RunReport::for_request(&Request::Diff(None));
            let combined = finalize_incomplete_outcome(
                &mut invalid_report,
                invalid_pending,
                DriverError::NoSelectedWork,
            );
            let chain = format_error_chain(&combined);
            assert!(chain.contains(&format_error_chain(&DriverError::NoSelectedWork)));
            assert!(chain.contains("duplicate mutant id `m-1`"));
        }

        fn mixed_witness_tools() -> super::super::Verification {
            use super::super::alloc::sync::Arc;
            use super::super::{Journal, MutationCampaign, Observation, Verification};
            use crate::mutation::{Candidate, MutantId};
            use crate::workspace::{PackageName, SourcePath};
            use crate::{CheckEvidence, EditSpan, JournalEvent, SourceSubstitution};
            use serde_json::{Value, json};

            Verification {
                inventory: |_| {
                    let pkg = PackageName::try_new("mixed_witness".to_owned()).expect("pkg");
                    let file = SourcePath::try_new("src/lib.rs".to_owned()).expect("path");
                    let mk = |id: &str, lo: usize, hi: usize, orig: &str, repl: &str| Candidate {
                        campaign: MutationCampaign::Rust,
                        file: file.clone(),
                        function: None,
                        id: MutantId::try_new(id.to_owned()).expect("id"),
                        package: pkg.clone(),
                        substitution: Arc::new(
                            SourceSubstitution::try_new(
                                EditSpan::try_new(lo, hi).expect("span"),
                                orig.to_owned(),
                                repl.to_owned(),
                            )
                            .expect("sub"),
                        ),
                    };
                    Ok(vec![
                        mk("m-valid", 33, 34, ">", ">="),
                        mk("m-bad", 35, 36, "1", "2"),
                    ])
                },
                foundation: |_, _| Ok(vec!["cargo check".to_owned()]),
                evaluate: |checkout, _, output, challenges, _, observations| {
                    let journal = Journal::open(output, checkout.tree())?;
                    let valid_id = challenges
                        .iter()
                        .find(|challenge| challenge.candidate.id.as_inner() == "m-valid")
                        .expect("m-valid challenge")
                        .candidate
                        .id
                        .clone();
                    let bad_id = challenges
                        .iter()
                        .find(|challenge| challenge.candidate.id.as_inner() == "m-bad")
                        .expect("m-bad challenge")
                        .candidate
                        .id
                        .clone();
                    let valid = Observation {
                        detail: json!("verus rejected"),
                        evidence: CheckEvidence::Proof,
                        id: valid_id,
                    };
                    journal.record(&JournalEvent::Restored {
                        details: Value::Null,
                        mutant: valid.id.clone(),
                    })?;
                    journal.record(&JournalEvent::MutantVerdict {
                        details: serde_json::to_value(&valid)?,
                        mutant: valid.id.clone(),
                    })?;
                    observations.push(valid);
                    let numeric: i32 = 42;
                    observations.push(Observation {
                        detail: json!(numeric),
                        evidence: CheckEvidence::Proof,
                        id: bad_id,
                    });
                    Ok(())
                },
            }
        }

        #[test]
        fn rejects_invalid_evaluator_witness_while_retaining_confirmed_mutants_and_skipped_files()
        -> super::super::test_support::TestResult {
            use super::super::test_support::ensure_ok;
            use super::super::tests::run::arrange_git_repo;
            use super::super::{ExecutionMode, Request, RunEvidence, Status, verify_with_options};
            use std::path::Path;

            let manifest =
                "[package]\nname = \"mixed_witness\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
            let initial_lib = concat!(
                "pub fn alpha(x: i32) -> bool { x > 0 }\n",
                "#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } }\n",
                "#[cfg(test)] mod proptests { mod alpha { #[test] fn ok() {} } }\n",
            );
            let updated_lib = concat!(
                "pub fn alpha(x: i32) -> bool { x > 1 }\n",
                "#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } }\n",
                "#[cfg(test)] mod proptests { mod alpha { #[test] fn ok() {} } }\n",
            );
            let (_temp, root) = arrange_git_repo(
                manifest,
                &[
                    ("src/lib.rs", initial_lib.as_bytes()),
                    ("README.md", b"initial\n"),
                    ("notes.txt", b"initial\n"),
                ],
                &[
                    ("src/lib.rs", updated_lib.as_bytes()),
                    ("README.md", b"updated\n"),
                    ("notes.txt", b"updated\n"),
                ],
            )?;

            let tools = mixed_witness_tools();
            let report = verify_with_options(
                &Request::Diff(None),
                ExecutionMode::MutationOnly { jobs: None },
                Ok(root),
                &tools,
            );
            ensure_ok(
                report.outcome.status() == Status::Incomplete,
                format!("expected incomplete status, got {report:?}"),
            )?;
            ensure_ok(
                report
                    .outcome
                    .error()
                    .is_some_and(|msg| msg.contains("m-bad") && msg.contains("invalid witness")),
                format!(
                    "expected invalid witness error, got {:?}",
                    report.outcome.error()
                ),
            )?;
            let evidence = report
                .outcome
                .evidence()
                .ok_or("expected retained evidence on incomplete report")?;
            ensure_ok(
                evidence
                    .skipped
                    .iter()
                    .any(|entry| entry.path == Path::new("notes.txt")),
                format!(
                    "expected notes.txt retained in skipped, got {:?}",
                    evidence.skipped
                ),
            )?;
            ensure_ok(
                evidence
                    .foundation_checks
                    .iter()
                    .any(|check| check.as_inner() == "cargo check"),
                format!(
                    "expected foundation check retained, got {:?}",
                    evidence.foundation_checks
                ),
            )?;
            #[expect(
                clippy::pattern_type_mismatch,
                reason = "borrow RunEvidence cleanly without ref patterns"
            )]
            let RunEvidence::Verification(verif) = &evidence.detail else {
                return Err("expected verification evidence".into());
            };
            ensure_ok(
                verif.mutants.len() == 1
                    && verif
                        .mutants
                        .first()
                        .is_some_and(|row| row.id.as_inner() == "m-valid"),
                format!("expected only m-valid retained, got {:?}", verif.mutants),
            )
        }
    }

    mod verify {
        use super::super::test_support::TestResult;
        #[test]
        fn preserves_a_completed_explicit_survivor() -> TestResult {
            super::super::test_support::named_request("parser", false)
        }

        #[test]
        fn stays_mutation_only_while_options_default_enables_coverage_and_mutate() -> TestResult {
            super::super::test_support::verify_runs_mutation_only()
        }
    }

    pub(super) mod run {
        use super::super::test_support::{self, TestResult, ensure_ok};
        use super::super::{git_command, project_regression_paths, regression_paths};
        use core::iter::once;
        use serde_json::json;
        use std::{
            fs,
            path::{Path, PathBuf},
        };

        #[test]
        fn ignores_default_seed_outside_the_checkout_root() -> TestResult {
            let sources = once((PathBuf::new(), PathBuf::new())).collect();
            let inputs = [Path::new("lib.rs"), Path::new("parser.rs")]
                .into_iter()
                .collect();
            ensure_ok(
                project_regression_paths(sources, &inputs)?.is_empty(),
                "expected empty regression seeds",
            )
        }

        #[test]
        fn includes_new_rust_sources_and_ignores_generated_files() -> TestResult {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path().canonicalize()?;
            ensure_ok(
                git_command(&root).arg("init").output()?.status.success(),
                "git init failed",
            )?;
            fs::create_dir_all(root.join("src"))?;
            fs::write(root.join(".gitignore"), "src/generated.rs\n")?;
            fs::write(root.join("src/new_module.rs"), "")?;
            fs::write(root.join("src/generated.rs"), "")?;
            fs::write(root.join("build.rs"), "")?;
            fs::write(root.join("unrelated.rs"), "")?;
            fs::create_dir_all(root.join("member"))?;
            fs::write(root.join("member/lib.rs"), "")?;
            fs::write(root.join("member/inner.rs"), "")?;
            let project = json!({
                "workspace_members": ["root", "member"],
                "packages": [
                    {"id": "root", "manifest_path": root.join("Cargo.toml"), "targets": [
                        {"kind": ["custom-build"], "src_path": root.join("build.rs")}
                    ]},
                    {"id": "member", "manifest_path": root.join("member/Cargo.toml"), "targets": [
                        {"kind": ["lib"], "src_path": root.join("member/lib.rs")}
                    ]},
                ]
            });
            ensure_ok(
                regression_paths(&root, &project)?
                    == [
                        PathBuf::from("member/proptest-regressions/lib.txt"),
                        PathBuf::from("proptest-regressions/inner.txt"),
                        PathBuf::from("proptest-regressions/lib.txt"),
                        PathBuf::from("proptest-regressions/new_module.txt"),
                    ],
                "unexpected regression paths",
            )
        }

        #[test]
        fn projects_custom_target_regression_paths() -> TestResult {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path().canonicalize()?;
            ensure_ok(
                git_command(&root).arg("init").output()?.status.success(),
                "git init failed",
            )?;
            fs::create_dir_all(root.join("custom/probe"))?;
            fs::create_dir_all(root.join("other"))?;
            for path in ["custom/lib.rs", "custom/probe/case.rs", "other/entry.rs"] {
                fs::write(root.join(path), "")?;
            }
            let project = json!({
                "workspace_members": ["root"],
                "packages": [{
                    "id": "root",
                    "manifest_path": root.join("Cargo.toml"),
                    "targets": [
                        {"kind": ["lib"], "src_path": root.join("custom/lib.rs")},
                        {"kind": ["bin"], "src_path": root.join("other/entry.rs")},
                    ],
                }]
            });
            let seeds = regression_paths(&root, &project)?;
            for seed in [
                "proptest-regressions/probe/case.txt",
                "other/entry.proptest-regressions",
            ] {
                ensure_ok(
                    seeds.contains(&PathBuf::from(seed)),
                    format!("missing seed {seed}"),
                )?;
            }
            Ok(())
        }

        #[test]
        fn ignores_ineligible_targets_and_normalizes_target_sources() -> TestResult {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path().canonicalize()?;
            ensure_ok(
                git_command(&root).arg("init").output()?.status.success(),
                "git init failed",
            )?;
            fs::create_dir_all(root.join("crates/app/src"))?;
            fs::create_dir_all(root.join("crates/app/custom"))?;
            fs::create_dir_all(root.join("fuzz"))?;
            for file in [
                "crates/app/src/lib.rs",
                "crates/app/custom/entry.rs",
                "fuzz/wire_input.rs",
                "demo.rs",
                "unrelated.rs",
            ] {
                fs::write(root.join(file), "")?;
            }
            let project = json!({
                "workspace_members": ["app"],
                "packages": [
                    {
                        "id": "app",
                        "name": "app",
                        "manifest_path": root.join("crates/app/Cargo.toml"),
                        "features": {"default": [], "inference-fuzz": []},
                        "targets": [
                            {"name": "app", "kind": ["lib"], "src_path": root.join("crates/app/src/../custom/entry.rs"), "test": true},
                            {"name": "wire-input", "kind": ["bin"], "src_path": root.join("fuzz/wire_input.rs"), "required-features": ["inference-fuzz"], "test": false},
                            {"name": "demo", "kind": ["example"], "src_path": root.join("demo.rs"), "test": false}
                        ]
                    },
                    {
                        "id": "excluded",
                        "name": "excluded",
                        "manifest_path": root.join("excluded/Cargo.toml"),
                        "targets": [
                            {"name": "excluded", "kind": ["lib"], "src_path": root.join("unrelated.rs"), "test": true}
                        ]
                    }
                ]
            });
            let seeds = regression_paths(&root, &project)?;
            ensure_ok(
                seeds.contains(&PathBuf::from("crates/app/proptest-regressions/lib.txt")),
                "missing default lib seed",
            )?;
            ensure_ok(
                seeds.contains(&PathBuf::from(
                    "crates/app/custom/entry.proptest-regressions",
                )),
                "missing normalized custom entry seed",
            )?;
            ensure_ok(
                !seeds.contains(&PathBuf::from("unrelated.proptest-regressions")),
                "unexpected excluded package seed",
            )?;
            ensure_ok(
                !seeds.contains(&PathBuf::from("demo.proptest-regressions")),
                "unexpected example target seed",
            )?;
            ensure_ok(
                !seeds.contains(&PathBuf::from("fuzz/wire_input.proptest-regressions")),
                "unexpected feature-gated bin seed",
            )
        }

        #[test]
        fn rejects_nominal_drift_in_a_committed_selection() -> TestResult {
            test_support::nominal_drift()
        }

        #[test]
        fn checks_committed_and_dirty_type_bindings() -> TestResult {
            test_support::nominal_changes("Record")
        }

        #[test]
        fn binds_declarations_to_the_verified_package_and_source() -> TestResult {
            test_support::declarations("inspect", true, u8::MAX)
        }

        #[test]
        fn qualifies_multi_hop_module_routers() -> TestResult {
            test_support::nested_module_routers("zeta")
        }

        #[test]
        fn skips_non_production_diff_files_and_rejects_src_orphans() -> TestResult {
            test_support::skips_non_production_diff_files()
        }

        #[test]
        fn passes_with_explicit_evidence_when_selected_function_has_zero_mutants() -> TestResult {
            test_support::zero_mutant_function()
        }

        #[test]
        fn withdraws_foundation_claims_when_journal_rejects_blank_receipt() -> TestResult {
            test_support::foundation_journal_rejection()
        }

        /// Verify `assess` leaves `foundation_checks` empty when `journal.record` fails.
        pub(in crate::driver) fn check_foundation_record_order(added_type: &str) -> TestResult {
            use super::super::{
                Checkout, DriverError, ExecutionMode, FoundationError, Journal, PendingEvidence,
                Request, RunReport, Verification, assess, metadata,
            };
            use crate::execution::ExecutionError;
            use std::process::Command;
            use std::{fs, io};

            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            fs::create_dir_all(root.join("src"))?;
            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"decl_order\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            )?;
            fs::write(root.join(".gitignore"), "/target/\n")?;
            fs::write(root.join("src/lib.rs"), "pub struct Initial;\n")?;
            let lockfile = Command::new("cargo")
                .args(["generate-lockfile", "--offline"])
                .current_dir(&root)
                .status()?;
            ensure_ok(lockfile.success(), "cargo generate-lockfile failed")?;
            for args in [
                &["init", "-q"][..],
                &["add", "."][..],
                &[
                    "-c",
                    "user.name=RTI",
                    "-c",
                    "user.email=rti@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "initial",
                ][..],
            ] {
                let status = git_command(&root).args(args).status()?;
                ensure_ok(status.success(), format!("git {args:?} failed"))?;
            }
            fs::write(
                root.join("src/lib.rs"),
                format!("pub struct Initial;\npub struct {added_type};\n"),
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let project = metadata(&root, |cmd| Ok(cmd.output()?))?;
            let run_dir = root.join("target/rti/run-foundation-order");
            fs::create_dir_all(&run_dir)?;
            let journal = Journal::create(&run_dir, checkout.tree())?;
            let mut report = RunReport::for_request(&Request::Diff(None));
            let mut pending = PendingEvidence::default();
            let tools = Verification {
                inventory: |_| Ok(Vec::new()),
                foundation: |co, _| {
                    let dir = co.root().join("target/rti/run-foundation-order");
                    fs::write(dir.join("foundation-called"), b"1")
                        .map_err(FoundationError::runner)?;
                    fs::write(dir.join("events.jsonl"), "corrupted\n")
                        .map_err(FoundationError::runner)?;
                    Ok(vec!["cargo check".to_owned()])
                },
                evaluate: |_, _, _, _, _, _| Err(ExecutionError::Io(io::Error::other("unused"))),
            };

            let result = assess(
                &checkout,
                &project,
                &Request::Diff(None),
                ExecutionMode::MutationOnly { jobs: None },
                &run_dir,
                &journal,
                &tools,
                &mut report,
                &mut pending,
            );
            ensure_ok(
                run_dir.join("foundation-called").exists(),
                "expected foundation callback to execute",
            )?;
            ensure_ok(
                matches!(&result, Err(DriverError::Io(err)) if err.kind() == io::ErrorKind::InvalidData),
                format!("expected InvalidData journal error from assess, got {result:?}"),
            )?;
            ensure_ok(
                pending.foundation_checks.is_empty(),
                format!(
                    "expected empty foundation_checks after failed journal.record, got {:?}",
                    pending.foundation_checks
                ),
            )
        }

        #[test]
        fn leaves_foundation_checks_empty_when_journal_record_fails() -> TestResult {
            check_foundation_record_order("Added")
        }

        #[test]
        fn verifies_selected_source_and_reports_independent_outcomes() -> TestResult {
            test_support::campaign("parse", 0, false)?;
            test_support::campaign("encode", u8::MAX, true)
        }

        /// Arrange an ephemeral Git and Cargo checkout with committed `before_files` and dirty `after_files`.
        pub(in crate::driver) fn arrange_git_repo(
            manifest: &str,
            before_files: &[(&str, &[u8])],
            after_files: &[(&str, &[u8])],
        ) -> TestResult<(tempfile::TempDir, PathBuf)> {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            fs::create_dir_all(root.join("src"))?;
            fs::write(root.join("Cargo.toml"), manifest)?;
            fs::write(
                root.join("Cargo.lock"),
                "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"trial\"\nversion = \"0.1.0\"\n",
            )?;
            for &(rel, content) in before_files {
                let target = root.join(rel);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(target, content)?;
            }
            ensure_ok(
                git_command(&root)
                    .args(["init", "-q"])
                    .output()?
                    .status
                    .success(),
                "git init failed",
            )?;
            ensure_ok(
                git_command(&root)
                    .args(["add", "."])
                    .output()?
                    .status
                    .success(),
                "git add failed",
            )?;
            ensure_ok(
                git_command(&root)
                    .args([
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.com",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "-q",
                        "-m",
                        "initial",
                    ])
                    .output()?
                    .status
                    .success(),
                "git commit failed",
            )?;
            for &(rel, content) in after_files {
                let target = root.join(rel);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(target, content)?;
            }
            Ok((temp, root))
        }

        /// Build a foundation-only verification harness that rejects unexpected mutation runs.
        pub(in crate::driver) fn foundation_only_tools() -> super::super::Verification {
            use super::super::{DiscoveryError, ExecutionError, Verification};
            use std::io;

            Verification {
                inventory: |_| {
                    Err(DiscoveryError::Io(io::Error::other(
                        "unexpected mutation discovery",
                    )))
                },
                foundation: |_, _| Ok(vec!["cargo check".to_owned()]),
                evaluate: |_, _, _, _, _, _| {
                    Err(ExecutionError::Io(io::Error::other(
                        "unexpected mutation evaluation",
                    )))
                },
            }
        }

        /// Default minimal Cargo manifest for driver scope fixtures.
        pub(in crate::driver) const DEFAULT_MANIFEST: &str =
            "[package]\nname = \"trial\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";

        /// Minimal Cargo metadata matching `DEFAULT_MANIFEST` without spawning `cargo metadata`.
        pub(in crate::driver) fn default_project(root: &Path) -> serde_json::Value {
            json!({
                "workspace_members": ["trial"],
                "target_directory": root.join("target"),
                "packages": [{
                    "id": "trial",
                    "name": "trial",
                    "manifest_path": root.join("Cargo.toml"),
                    "metadata": null,
                    "targets": [{
                        "name": "trial",
                        "kind": ["lib"],
                        "src_path": root.join("src/lib.rs"),
                        "test": true
                    }]
                }]
            })
        }

        #[test]
        fn rejects_malformed_metadata_for_nested_manifest_in_scope() -> TestResult {
            use super::super::{Checkout, DriverError, scope};

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[
                    ("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n"),
                    (
                        "sub/Cargo.toml",
                        b"[package]\nname = \"sub\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
                    ),
                ],
                &[(
                    "sub/Cargo.toml",
                    b"[package]\nname = \"sub\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
                )],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;

            let result = scope(&root, &comparison, &json!({}));

            ensure_ok(
                matches!(&result, Err(DriverError::Workspace(_))),
                format!(
                    "expected nested workspace metadata error, got {}",
                    result.is_ok()
                ),
            )
        }

        #[test]
        fn rejects_malformed_metadata_for_changed_manifest_in_scope() -> TestResult {
            use super::super::{Checkout, DriverError, scope};

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[(
                    "Cargo.toml",
                    b"[package]\nname = \"trial\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
                )],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;

            let result = scope(&root, &comparison, &json!({}));

            ensure_ok(
                matches!(&result, Err(DriverError::Workspace(_))),
                format!("expected workspace metadata error, got {}", result.is_ok()),
            )
        }

        #[test]
        fn rejects_non_utf8_before_rust_source_in_scope() -> TestResult {
            use super::super::{Status, run};

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n\xff")],
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report
                        .outcome
                        .error()
                        .is_some_and(|msg| msg.contains("invalid UTF-8")),
                format!("expected invalid UTF-8 error, got {report:?}"),
            )
        }

        #[test]
        fn rejects_invalid_verus_metadata_when_qualifying_declarations() -> TestResult {
            use super::super::{Status, run};

            let manifest = concat!(
                "[package]\nname = \"trial\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
                "[package.metadata.verus]\nverify = \"invalid\"\n",
            );
            let (_temp, root) = arrange_git_repo(
                manifest,
                &[(
                    "src/lib.rs",
                    b"vstd::prelude::verus! { pub fn alpha() -> u8 { 1 } }\n",
                )],
                &[(
                    "src/lib.rs",
                    b"pub struct Added;\nvstd::prelude::verus! { pub fn alpha() -> u8 { 2 } }\n",
                )],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report
                        .outcome
                        .error()
                        .is_some_and(|msg| msg.contains("verify")),
                format!("expected invalid Verus metadata error, got {report:?}"),
            )
        }

        #[test]
        fn rejects_unnormalized_root_prefix_for_declaration_directory() -> TestResult {
            use super::super::{Checkout, DriverError, scope};

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[(
                    "src/lib.rs",
                    b"pub struct Added;\npub fn alpha() -> u8 { 1 }\n",
                )],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let project = json!({
                "workspace_members": ["trial"],
                "packages": [{
                    "id": "trial",
                    "name": "trial",
                    "manifest_path": root.join("Cargo.toml"),
                    "targets": [{
                        "name": "trial",
                        "kind": ["lib"],
                        "src_path": root.join("src/lib.rs")
                    }]
                }]
            });
            let unnormalized = root.join("src/..");

            let result = scope(&unnormalized, &comparison, &project);

            ensure_ok(
                matches!(&result, Err(DriverError::StripPrefix(_))),
                format!("expected StripPrefix error, got {}", result.is_ok()),
            )
        }

        #[test]
        fn rejects_non_utf8_before_source_in_nominal_check() -> TestResult {
            use super::super::{Checkout, DriverError, Journal, nominal_check};
            use crate::declaration::QualifiedDeclaration;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n\xff")],
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let journal_dir = root.join("target/journal");
            fs::create_dir_all(&journal_dir)?;
            let journal = Journal::create(&journal_dir, checkout.tree())?;
            let declarations = [QualifiedDeclaration {
                external_test: false,
                path: PathBuf::from("src/lib.rs"),
            }];

            let result = nominal_check(&checkout, &comparison, &declarations, &journal, &json!({}));

            ensure_ok(
                matches!(&result, Err(DriverError::InvalidUtf8 { path, source }) if path == Path::new("src/lib.rs") && !source.to_string().is_empty()),
                format!("expected InvalidUtf8 error, got {result:?}"),
            )
        }

        #[test]
        fn rejects_non_utf8_after_source_in_nominal_check() -> TestResult {
            use super::super::{Checkout, DriverError, Journal, nominal_check};
            use crate::declaration::QualifiedDeclaration;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n\xff")],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let journal_dir = root.join("target/journal");
            fs::create_dir_all(&journal_dir)?;
            let journal = Journal::create(&journal_dir, checkout.tree())?;
            let declarations = [QualifiedDeclaration {
                external_test: false,
                path: PathBuf::from("src/lib.rs"),
            }];

            let result = nominal_check(&checkout, &comparison, &declarations, &journal, &json!({}));

            ensure_ok(
                matches!(&result, Err(DriverError::InvalidUtf8 { path, source }) if path == Path::new("src/lib.rs") && !source.to_string().is_empty()),
                format!("expected InvalidUtf8 error, got {result:?}"),
            )
        }

        #[test]
        fn rejects_changed_nominal_binding_in_nominal_check() -> TestResult {
            use super::super::{Checkout, DriverError, Journal, nominal_check};
            use crate::declaration::QualifiedDeclaration;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub struct Before;\n")],
                &[("src/lib.rs", b"pub struct After;\n")],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let journal_dir = root.join("target/journal");
            fs::create_dir_all(&journal_dir)?;
            let journal = Journal::create(&journal_dir, checkout.tree())?;
            let declarations = [QualifiedDeclaration {
                external_test: false,
                path: PathBuf::from("src/lib.rs"),
            }];

            let result = nominal_check(&checkout, &comparison, &declarations, &journal, &json!({}));

            ensure_ok(
                matches!(&result, Err(DriverError::Selection(_))),
                format!("expected Selection nominal error, got {result:?}"),
            )
        }

        #[test]
        fn rejects_unwritable_journal_in_nominal_check() -> TestResult {
            use super::super::{Checkout, DriverError, Journal, nominal_check};
            use crate::declaration::QualifiedDeclaration;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[(
                    "src/lib.rs",
                    b"pub fn alpha() -> u8 { 1 }\npub struct Added;\n",
                )],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let journal_dir = root.join("target/journal");
            fs::create_dir_all(&journal_dir)?;
            let journal = Journal::create(&journal_dir, checkout.tree())?;
            let events_path = journal_dir.join("events.jsonl");
            fs::remove_file(&events_path)?;
            fs::create_dir_all(&events_path)?;
            let declarations = [QualifiedDeclaration {
                external_test: false,
                path: PathBuf::from("src/lib.rs"),
            }];

            let result = nominal_check(&checkout, &comparison, &declarations, &journal, &json!({}));

            ensure_ok(
                matches!(&result, Err(DriverError::Io(_))),
                format!("expected Io journal error, got {result:?}"),
            )
        }

        #[test]
        fn rejects_inconsistent_scope_owner_in_scope_with() -> TestResult {
            use super::super::{Checkout, DriverError, scope_with};

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 2 }\n")],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let project = default_project(&root);

            let result = scope_with(
                &root,
                &comparison,
                &project,
                &|file| comparison.working(file),
                |_, _, function| {
                    Err(DriverError::InconsistentScope {
                        identity: function.identity.as_inner().to_owned(),
                    })
                },
            );

            ensure_ok(
                matches!(&result, Err(DriverError::InconsistentScope { identity }) if identity == "alpha"),
                format!("expected InconsistentScope, got {}", result.is_ok()),
            )
        }

        #[test]
        fn rejects_conflicting_duplicate_function_in_add_owner() -> TestResult {
            use super::super::{BTreeMap, DriverError, add_owner};
            use crate::selection::{changed_functions, source_targets_at};
            use crate::workspace::SourcePath;

            let before = "pub fn alpha() -> u8 { 1 }\n";
            let after_a = "pub fn alpha() -> u8 { 2 }\n";
            let after_b = "pub fn alpha() -> u8 { 22 }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before.as_bytes())],
                &[("src/lib.rs", after_a.as_bytes())],
            )?;
            let project = default_project(&root);
            let targets = source_targets_at(&root, Path::new("src/lib.rs"), &project, &|path| {
                Ok(fs::read(root.join(path)).ok())
            })?;
            let Some(target) = targets.first() else {
                return Err("expected single target".into());
            };
            let lib_path = SourcePath::try_new(String::from("src/lib.rs"))?;
            let first_sel = changed_functions(&lib_path, &[], before, after_a, after_a)?;
            let Some(first) = first_sel.functions.into_iter().next() else {
                return Err("expected selected owner".into());
            };
            let second_sel = changed_functions(&lib_path, &[], before, after_b, after_b)?;
            let Some(conflicting) = second_sel.functions.into_iter().next() else {
                return Err("expected conflicting owner".into());
            };
            let mut owners = BTreeMap::new();
            add_owner(&mut owners, target, first)?;

            let result = add_owner(&mut owners, target, conflicting);

            ensure_ok(
                matches!(&result, Err(DriverError::InconsistentScope { identity }) if identity == "alpha"),
                format!("expected InconsistentScope from add_owner, got {result:?}"),
            )
        }

        #[test]
        fn rejects_working_source_read_error_in_scope_with() -> TestResult {
            use super::super::{Checkout, CheckoutError, DriverError, add_owner, scope_with};
            use core::cell::Cell;
            use std::io;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 2 }\n")],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let project = default_project(&root);
            let calls = Cell::<u8>::new(0);

            let result = scope_with(
                &root,
                &comparison,
                &project,
                &|file| {
                    let count = calls.get();
                    calls.set(count.wrapping_add(1));
                    if count == 2 {
                        return Err(CheckoutError::Io(io::Error::other("read failed")));
                    }
                    comparison.working(file)
                },
                add_owner,
            );

            ensure_ok(
                matches!(&result, Err(DriverError::Checkout(_))),
                format!("expected Checkout error, got {}", result.is_ok()),
            )
        }

        #[test]
        fn rejects_missing_working_source_in_scope_with() -> TestResult {
            use super::super::{Checkout, DriverError, add_owner, scope_with};
            use core::cell::Cell;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 2 }\n")],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let project = default_project(&root);
            let calls = Cell::<u8>::new(0);

            let result = scope_with(
                &root,
                &comparison,
                &project,
                &|file| {
                    let count = calls.get();
                    calls.set(count.wrapping_add(1));
                    if count == 2 {
                        return Ok(None);
                    }
                    comparison.working(file)
                },
                add_owner,
            );

            ensure_ok(
                matches!(&result, Err(DriverError::MissingWorkingSource { path }) if path.as_inner() == "src/lib.rs"),
                format!("expected MissingWorkingSource, got {}", result.is_ok()),
            )
        }

        #[test]
        fn rejects_non_utf8_working_source_in_scope_with() -> TestResult {
            use super::super::{Checkout, DriverError, add_owner, scope_with};
            use core::cell::Cell;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 2 }\n")],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let project = default_project(&root);
            let calls = Cell::<u8>::new(0);

            let result = scope_with(
                &root,
                &comparison,
                &project,
                &|file| {
                    let count = calls.get();
                    calls.set(count.wrapping_add(1));
                    if count == 2 {
                        return Ok(Some(vec![u8::MAX]));
                    }
                    comparison.working(file)
                },
                add_owner,
            );

            ensure_ok(
                matches!(&result, Err(DriverError::FromUtf8(_))),
                format!("expected FromUtf8 error, got {}", result.is_ok()),
            )
        }

        #[test]
        fn loads_working_owner_source_when_root_is_non_canonical() -> TestResult {
            use super::super::{Checkout, scope};
            use crate::workspace::SourcePath;

            let after = "pub fn alpha() -> u8 { 2 }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[("src/lib.rs", after.as_bytes())],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let project = default_project(&root);
            let non_canonical = root.join("src/..");

            let scoped = scope(&non_canonical, &comparison, &project)?;

            let lib_path = SourcePath::try_new(String::from("src/lib.rs"))?;
            ensure_ok(
                scoped.sources.get(&lib_path).map(String::as_str) == Some(after),
                format!("expected working source bytes, got {:?}", scoped.sources),
            )
        }

        #[test]
        fn skips_external_test_file_with_local_struct_in_nominal_check() -> TestResult {
            use super::super::{Checkout, Journal, nominal_check};
            use crate::declaration::QualifiedDeclaration;

            let lib = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests;\n";
            let before = b"mod alpha { #[test] fn ok() {} }\nmod orphan { struct Fixture; #[test] fn stale() {} }\n";
            let after = b"mod alpha { #[test] fn ok() {} }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", lib), ("src/tests.rs", before)],
                &[("src/tests.rs", after)],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let journal_dir = root.join("target/journal");
            fs::create_dir_all(&journal_dir)?;
            let journal = Journal::create(&journal_dir, checkout.tree())?;
            let declarations = [QualifiedDeclaration {
                external_test: true,
                path: PathBuf::from("src/tests.rs"),
            }];

            let result =
                nominal_check(&checkout, &comparison, &declarations, &journal, &json!({}))?;

            ensure_ok(
                result.is_none(),
                format!("external test file must be skipped by nominal_check, got {result:?}"),
            )
        }

        #[test]
        fn tags_external_test_declarations_separately_from_production_declarations() -> TestResult {
            use super::super::{Checkout, scope};
            use crate::declaration::QualifiedDeclaration;

            let lib_before = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests;\n";
            let lib_after =
                b"pub struct Added;\npub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests;\n";
            let tests_before = b"mod alpha { #[test] fn ok() {} }\n";
            let tests_after = b"// comment\nmod alpha { #[test] fn ok() {} }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", lib_before), ("src/tests.rs", tests_before)],
                &[("src/lib.rs", lib_after), ("src/tests.rs", tests_after)],
            )?;
            let checkout = Checkout::capture(&root, &root.join("target"), &[])?;
            let comparison = checkout.comparison(None)?;
            let project = default_project(&root);

            let scoped = scope(&root, &comparison, &project)?;

            ensure_ok(
                scoped.declarations.contains(&QualifiedDeclaration {
                    external_test: false,
                    path: PathBuf::from("src/lib.rs"),
                }) && scoped.declarations.contains(&QualifiedDeclaration {
                    external_test: true,
                    path: PathBuf::from("src/tests.rs"),
                }),
                format!("unexpected tagged declarations: {:?}", scoped.declarations),
            )
        }

        #[test]
        fn allows_deleting_inline_orphan_while_owner_suites_remain() -> TestResult {
            use super::super::run;

            let before = b"pub fn alpha() -> u8 { let line = 1; line }\npub fn column() -> u8 { 1 }\n#[cfg(test)] mod proptests { mod alpha { #[test] fn prop() {} } }\n#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } mod orphan { struct Fixture; #[test] fn stale() {} } }\n";
            let after = b"pub fn alpha() -> u8 { let line = 1; line }\npub fn column() -> u8 { 1 }\n#[cfg(test)] mod proptests { mod alpha { #[test] fn prop() {} } }\n#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == super::super::Status::Passed
                    && report.scope.is_empty()
                    && report.outcome.evidence().is_some_and(|ev| {
                        ev.foundation_checks
                            .iter()
                            .map(|check| check.as_inner().as_str())
                            .eq(["cargo check"])
                    }),
                format!("expected passed foundation-only report, got {report:?}"),
            )
        }

        #[test]
        fn allows_deleting_entire_inline_orphaned_test_module() -> TestResult {
            use super::super::{Status, run};

            let before = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { struct Fixture; #[test] fn stale() {} } }\n";
            let after = b"pub fn alpha() -> u8 { 1 }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Passed
                    && report.scope.is_empty()
                    && report.outcome.evidence().is_some_and(|ev| {
                        ev.foundation_checks
                            .iter()
                            .map(|check| check.as_inner().as_str())
                            .eq(["cargo check"])
                    }),
                format!("expected passed foundation-only report, got {report:?}"),
            )
        }

        #[test]
        fn allows_deleting_sole_inline_orphan_leaving_empty_test_container() -> TestResult {
            use super::super::{Status, run};

            let before = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests {}\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Passed
                    && report.scope.is_empty()
                    && report.outcome.evidence().is_some_and(|ev| {
                        ev.foundation_checks
                            .iter()
                            .map(|check| check.as_inner().as_str())
                            .eq(["cargo check"])
                    }),
                format!("expected passed report leaving empty mod tests, got {report:?}"),
            )
        }

        #[test]
        fn allows_deleting_nested_inline_orphan_container() -> TestResult {
            use super::super::{Status, run};

            let before = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } mod orphan { mod child { #[test] fn stale() {} } } }\n";
            let after = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Passed && report.scope.is_empty(),
                format!("expected passed report on nested orphan delete, got {report:?}"),
            )
        }

        #[test]
        fn allows_deleting_root_direct_orphan_test_module_without_public_owners() -> TestResult {
            use super::super::{Status, run};

            let before =
                b"fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests { #[test] fn stale() {} }\n";
            let after = b"fn helper() -> u8 { 1 }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Passed && report.scope.is_empty(),
                format!("expected passed report on root direct orphan delete, got {report:?}"),
            )
        }

        #[test]
        fn allows_deleting_inline_orphan_across_shebang_nested_and_verus_modules() -> TestResult {
            use super::super::{Status, run};

            let before = b"#!/usr/bin/env rust\nmod ext;\nmod inner { pub fn beta() -> u8 { 1 } #[cfg(test)] mod tests { mod beta { #[test] fn ok() {} } mod orphan { #[test] fn stale() {} } } }\n::vstd::prelude::verus! { pub fn verified() -> u8 { 2 } #[cfg(test)] mod tests { mod verified { #[test] fn ok() {} } mod orphan { #[test] fn stale() {} } } }\n";
            let after = b"#!/usr/bin/env rust\nmod ext;\nmod inner { pub fn beta() -> u8 { 1 } #[cfg(test)] mod tests { mod beta { #[test] fn ok() {} } } }\n::vstd::prelude::verus! { pub fn verified() -> u8 { 2 } #[cfg(test)] mod tests { mod verified { #[test] fn ok() {} } } }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[
                    ("src/lib.rs", before),
                    ("src/ext.rs", b"pub fn ext_fn() {}\n"),
                ],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Passed && report.scope.is_empty(),
                format!("expected passed report across nested/verus modules, got {report:?}"),
            )
        }

        #[test]
        fn allows_deleting_orphan_with_fixture_struct_from_external_test_file() -> TestResult {
            use super::super::{Status, run};

            let lib = b"pub mod inner;\n";
            let inner = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests;\n";
            let before_tests = b"mod alpha { #[test] fn ok() {} }\nmod orphan { struct Fixture; #[test] fn stale() {} }\n";
            let after_tests = b"mod alpha { #[test] fn ok() {} }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[
                    ("src/lib.rs", lib),
                    ("src/inner.rs", inner),
                    ("src/inner/tests.rs", before_tests),
                ],
                &[("src/inner/tests.rs", after_tests)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Passed
                    && report.scope.is_empty()
                    && report.outcome.evidence().is_some_and(|ev| {
                        ev.foundation_checks
                            .iter()
                            .map(|check| check.as_inner().as_str())
                            .eq(["cargo check"])
                    }),
                format!("expected passed external orphan delete report, got {report:?}"),
            )
        }

        #[test]
        fn allows_deleting_sole_orphan_from_external_test_file_leaving_empty_file() -> TestResult {
            use super::super::{Status, run};

            let lib = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests;\n";
            let before_tests = b"mod orphan { struct Fixture; #[test] fn stale() {} }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", lib), ("src/tests.rs", before_tests)],
                &[("src/tests.rs", b"")],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Passed
                    && report.scope.is_empty()
                    && report.outcome.evidence().is_some_and(|ev| {
                        ev.foundation_checks
                            .iter()
                            .map(|check| check.as_inner().as_str())
                            .eq(["cargo check"])
                    }),
                format!("expected passed report emptying external tests.rs, got {report:?}"),
            )
        }

        #[test]
        fn rejects_emptying_direct_orphan_in_external_test_file_without_public_owners() -> TestResult
        {
            use super::super::{Status, run};

            let lib = b"fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests;\n";
            let before_tests = b"#[test] fn stale() {}\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", lib), ("src/tests.rs", before_tests)],
                &[("src/tests.rs", b"")],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report
                        .outcome
                        .error()
                        .is_some_and(|msg| msg.contains("has no public owner")),
                format!("expected retained direct external orphan rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_deleting_orphan_above_line_macro_const() -> TestResult {
            use super::super::{Status, run};

            let before = b"#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\npub const LIMIT: u32 = line!();\npub fn alpha() -> u32 { LIMIT }\n";
            let after = b"pub const LIMIT: u32 = line!();\npub fn alpha() -> u32 { LIMIT }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report.outcome.error().is_some_and(|msg| {
                        msg.contains("unsupported changed declaration") && msg.contains("mod tests")
                    }),
                format!("expected line!() guard rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_deleting_orphan_with_column_macro_const() -> TestResult {
            use super::super::{Status, run};

            let before = b"#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\npub const COL: u32 = { column!() };\npub fn alpha() -> u32 { COL }\n";
            let after = b"pub const COL: u32 = { column!() };\npub fn alpha() -> u32 { COL }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report.outcome.error().is_some_and(|msg| {
                        msg.contains("unsupported changed declaration") && msg.contains("mod tests")
                    }),
                format!("expected column!() guard rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_reordering_const_past_function_alongside_orphan_deletion() -> TestResult {
            use super::super::{Status, run};

            let before = b"pub const LIMIT: u32 = 1;\npub fn alpha() -> u32 { LIMIT }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after = b"pub fn alpha() -> u32 { LIMIT }\npub const LIMIT: u32 = 1;\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report.outcome.error().is_some_and(|msg| {
                        msg.contains("unsupported changed declaration")
                            && msg.contains("reordered declarations")
                    }),
                format!("expected production item reorder rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_reordering_surviving_inline_suites_alongside_orphan_deletion() -> TestResult {
            use super::super::{Status, run};

            let before = b"pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n#[cfg(test)] mod tests { mod alpha { #[test] fn a() {} } mod beta { #[test] fn b() {} } mod orphan { #[test] fn stale() {} } }\n";
            let after = b"pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n#[cfg(test)] mod tests { mod beta { #[test] fn b() {} } mod alpha { #[test] fn a() {} } }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report.outcome.error().is_some_and(|msg| {
                        msg.contains("unsupported changed declaration") && msg.contains("mod tests")
                    }),
                format!("expected surviving inline suite reorder rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_reordering_surviving_external_suites_alongside_orphan_deletion() -> TestResult {
            use super::super::{Status, run};

            let lib =
                b"pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n#[cfg(test)] mod tests;\n";
            let before_tests = b"mod alpha { #[test] fn a() {} }\nmod beta { #[test] fn b() {} }\nmod orphan { #[test] fn stale() {} }\n";
            let after_tests = b"mod beta { #[test] fn b() {} }\nmod alpha { #[test] fn a() {} }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", lib), ("src/tests.rs", before_tests)],
                &[("src/tests.rs", after_tests)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report.outcome.error().is_some_and(|msg| {
                        msg.contains("unsupported changed declaration")
                            && msg.contains("reordered declarations")
                    }),
                format!("expected surviving external suite reorder rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_editing_cfg_test_excluded_module_alongside_orphan_deletion() -> TestResult {
            use super::super::{Status, run};

            let before = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod plat { #[cfg(test)] mod tests { mod orphan { #[test] fn real() {} } } }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod plat { #[cfg(test)] mod tests {} }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report.outcome.error().is_some_and(|msg| {
                        msg.contains("unsupported changed declaration") && msg.contains("mod plat")
                    }),
                format!("expected cfg(test) excluded module rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_editing_inactive_feature_excluded_module_alongside_orphan_deletion() -> TestResult
        {
            use super::super::{Status, run};

            let before = b"pub fn alpha() -> u8 { 1 }\n#[cfg(not(feature = \"extra\"))] mod off { #[cfg(test)] mod tests { mod orphan { #[test] fn keep() {} } } }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after = b"pub fn alpha() -> u8 { 1 }\n#[cfg(not(feature = \"extra\"))] mod off { #[cfg(test)] mod tests {} }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report.outcome.error().is_some_and(|msg| {
                        msg.contains("unsupported changed declaration") && msg.contains("mod off")
                    }),
                format!("expected inactive-feature excluded module rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_deleting_orphan_inside_non_verus_macro_alongside_orphan_deletion() -> TestResult
        {
            use super::super::{Status, run};

            let before = b"macro_rules! opaque_macro { ($($tt:tt)*) => {}; }\npub fn alpha() -> u8 { 1 }\nopaque_macro! { #[cfg(test)] mod tests { mod orphan { #[test] fn hidden() {} } } }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after = b"macro_rules! opaque_macro { ($($tt:tt)*) => {}; }\npub fn alpha() -> u8 { 1 }\nopaque_macro! {}\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report.outcome.error().is_some_and(|msg| {
                        msg.contains("unsupported changed declaration")
                            && msg.contains("opaque_macro")
                    }),
                format!("expected non-Verus macro edit rejection, got {report:?}"),
            )
        }

        #[test]
        fn collects_only_active_inline_test_containers() -> TestResult {
            use super::super::{BTreeSet, SuiteKey, collect_test_containers};
            use crate::parser::parse_file;

            let file = parse_file(
                "#[cfg(test)] mod tests {}\n#[cfg(test)] mod proptests;\nmod ext;\nmod inner { #[cfg(test)] mod proptests {} }\n#[cfg(target_os = \"none\")] mod excluded { #[cfg(test)] mod tests {} }\n::vstd::prelude::verus! { #[cfg(test)] mod proptests {} }\n::vstd::prelude::verus! { ! }\nopaque_macro! { mod bogus { #[cfg(test)] mod tests {} } }\n",
            )?;
            let mut containers = BTreeSet::new();

            collect_test_containers(&file.items, &[], &mut containers);

            let expected = BTreeSet::from([
                SuiteKey::new(Vec::new(), "tests".to_owned(), Vec::new()),
                SuiteKey::new(vec!["inner".to_owned()], "proptests".to_owned(), Vec::new()),
                SuiteKey::new(Vec::new(), "proptests".to_owned(), Vec::new()),
            ]);
            ensure_ok(
                containers == expected,
                format!("expected active inline containers {expected:?}, got {containers:?}"),
            )
        }

        #[test]
        fn preserves_excluded_shadow_module_during_strip_production_items() -> TestResult {
            use super::super::{BTreeSet, SuiteKey, strip_production_items};
            use crate::parser::parse_file;
            use quote::ToTokens as _;

            let file = parse_file(
                "mod off { #[cfg(test)] mod tests { mod orphan { #[test] fn active() {} } } }\n#[cfg(target_os = \"none\")] mod off { #[cfg(test)] mod tests { mod orphan { #[test] fn excluded() {} } } }\n",
            )?;
            let deleted = BTreeSet::from([SuiteKey::new(
                vec!["off".to_owned()],
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            )]);
            let retained = BTreeSet::new();

            let stripped = strip_production_items(file.items, &[], &deleted, &retained);

            let rendered = stripped
                .iter()
                .map(|item| item.to_token_stream().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            ensure_ok(
                !rendered.contains("active") && rendered.contains("excluded"),
                format!(
                    "expected active orphan stripped and excluded shadow preserved, got {rendered}"
                ),
            )
        }

        #[test]
        fn detects_grouped_column_macro_in_contains_line_or_column_macro() -> TestResult {
            use super::super::contains_line_or_column_macro;
            use crate::parser::parse_file;
            use quote::ToTokens as _;

            let file = parse_file("pub const COL: u32 = { column!() };\n")?;

            let detected = contains_line_or_column_macro(file.to_token_stream());

            ensure_ok(
                detected,
                "expected grouped column!() macro to be detected".to_owned(),
            )
        }

        #[test]
        fn detects_raw_line_macro_in_contains_line_or_column_macro() -> TestResult {
            use super::super::contains_line_or_column_macro;
            use crate::parser::parse_file;
            use quote::ToTokens as _;

            let file = parse_file("pub const LINE: u32 = core::r#line!();\n")?;

            let detected = contains_line_or_column_macro(file.to_token_stream());

            ensure_ok(
                detected,
                "expected raw core::r#line!() macro to be detected".to_owned(),
            )
        }

        #[test]
        fn detects_raw_column_macro_in_contains_line_or_column_macro() -> TestResult {
            use super::super::contains_line_or_column_macro;
            use crate::parser::parse_file;
            use quote::ToTokens as _;

            let file = parse_file("pub const COL: u32 = core::r#column!();\n")?;

            let detected = contains_line_or_column_macro(file.to_token_stream());

            ensure_ok(
                detected,
                "expected raw core::r#column!() macro to be detected".to_owned(),
            )
        }

        #[test]
        fn admits_line_and_column_comparisons_and_non_group_bang_in_contains_line_or_column_macro()
        -> TestResult {
            use super::super::contains_line_or_column_macro;
            use crate::parser::parse_file;
            use quote::ToTokens as _;

            let file = parse_file(
                "pub fn check(line: u32, column: u32) -> bool { let _ = (line = (1)); opaque_macro!(line ! 0); line != 0 && column != 0 }\n",
            )?;

            let detected = contains_line_or_column_macro(file.to_token_stream());

            ensure_ok(
                !detected,
                "expected line/column comparisons and non-group bang to be admitted".to_owned(),
            )
        }

        #[test]
        fn drops_unretained_emptied_container_in_strip_production_items() -> TestResult {
            use super::super::{BTreeSet, SuiteKey, strip_production_items};
            use crate::parser::parse_file;
            use quote::ToTokens as _;

            let file = parse_file(
                "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n",
            )?;
            let deleted = BTreeSet::from([SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            )]);
            let retained = BTreeSet::new();

            let stripped = strip_production_items(file.items, &[], &deleted, &retained);

            let rendered = stripped
                .iter()
                .map(|item| item.to_token_stream().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            ensure_ok(
                rendered.contains("fn alpha") && !rendered.contains("mod tests"),
                format!("expected unretained emptied test container dropped, got {rendered}"),
            )
        }

        #[test]
        fn keeps_retained_emptied_container_in_strip_production_items() -> TestResult {
            use super::super::{BTreeSet, SuiteKey, strip_production_items};
            use crate::parser::parse_file;
            use quote::ToTokens as _;

            let file = parse_file(
                "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n",
            )?;
            let deleted = BTreeSet::from([SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            )]);
            let retained =
                BTreeSet::from([SuiteKey::new(Vec::new(), "tests".to_owned(), Vec::new())]);

            let stripped = strip_production_items(file.items, &[], &deleted, &retained);

            let rendered = stripped
                .iter()
                .map(|item| item.to_token_stream().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            ensure_ok(
                rendered.contains("mod tests") && !rendered.contains("orphan"),
                format!("expected retained emptied test container preserved, got {rendered}"),
            )
        }

        #[test]
        fn strips_admitted_orphan_in_declaration_inputs_when_deleted_set_non_empty() -> TestResult {
            use super::super::{BTreeSet, SuiteKey, declaration_inputs};
            use crate::selection::{Selection, source_targets_at};

            let before = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after = "pub fn alpha() -> u8 { 1 }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before.as_bytes())],
                &[("src/lib.rs", after.as_bytes())],
            )?;
            let project = default_project(&root);
            let targets = source_targets_at(&root, Path::new("src/lib.rs"), &project, &|path| {
                Ok(fs::read(root.join(path)).ok())
            })?;
            let Some(target) = targets.first() else {
                return Err("expected single target".into());
            };
            let result = Selection {
                functions: Vec::new(),
                all_functions_selected: false,
                declarations_changed: false,
                declarations_before: String::new(),
                declarations_after: String::new(),
                deleted_orphaned_suites: BTreeSet::from([SuiteKey::new(
                    Vec::new(),
                    "tests".to_owned(),
                    vec!["orphan".to_owned()],
                )]),
            };

            let (old, new) = declaration_inputs(Some(before), Some(after), &result, target);

            ensure_ok(
                old.as_deref()
                    .is_some_and(|stripped| !stripped.contains("orphan"))
                    && new.as_deref() == Some(after),
                format!("expected stripped before without orphan, got ({old:?}, {new:?})"),
            )
        }

        #[test]
        fn strips_external_orphan_under_production_tests_module() -> TestResult {
            use super::super::{BTreeSet, SuiteKey, strip_admitted_orphans};
            use crate::selection::source_targets_at;

            let before_tests =
                "mod alpha { #[test] fn ok() {} }\nmod orphan { #[test] fn stale() {} }\n";
            let after_tests = "mod alpha { #[test] fn ok() {} }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[
                    ("src/lib.rs", b"pub mod tests;\n"),
                    (
                        "src/tests.rs",
                        b"pub mod sub { pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests;\n}\n",
                    ),
                    ("src/tests/sub/tests.rs", before_tests.as_bytes()),
                ],
                &[("src/tests/sub/tests.rs", after_tests.as_bytes())],
            )?;
            let project = default_project(&root);
            let targets = source_targets_at(
                &root,
                Path::new("src/tests/sub/tests.rs"),
                &project,
                &|path| Ok(fs::read(root.join(path)).ok()),
            )?;
            let Some(target) = targets.first() else {
                return Err("expected external test target under production tests module".into());
            };
            let deleted = BTreeSet::from([SuiteKey::new(
                vec!["tests".to_owned(), "sub".to_owned()],
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            )]);

            let stripped = strip_admitted_orphans(before_tests, after_tests, target, &deleted);

            ensure_ok(
                stripped
                    .as_deref()
                    .is_some_and(|out| out.contains("mod alpha") && !out.contains("orphan")),
                format!("expected orphan stripped under production tests module, got {stripped:?}"),
            )
        }

        #[test]
        fn strips_direct_external_orphan_under_production_tests_module() -> TestResult {
            use super::super::{BTreeSet, SuiteKey, strip_admitted_orphans};
            use crate::selection::source_targets_at;

            let before_tests =
                "mod alpha { #[test] fn ok() {} }\nmod orphan { #[test] fn stale() {} }\n";
            let after_tests = "mod alpha { #[test] fn ok() {} }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[
                    ("src/lib.rs", b"pub mod tests;\n"),
                    (
                        "src/tests.rs",
                        b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests;\n",
                    ),
                    ("src/tests/tests.rs", before_tests.as_bytes()),
                ],
                &[("src/tests/tests.rs", after_tests.as_bytes())],
            )?;
            let project = default_project(&root);
            let targets =
                source_targets_at(&root, Path::new("src/tests/tests.rs"), &project, &|path| {
                    Ok(fs::read(root.join(path)).ok())
                })?;
            let Some(target) = targets.first() else {
                return Err("expected direct external test target under tests module".into());
            };
            let deleted = BTreeSet::from([SuiteKey::new(
                vec!["tests".to_owned()],
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            )]);

            let stripped = strip_admitted_orphans(before_tests, after_tests, target, &deleted);

            ensure_ok(
                stripped
                    .as_deref()
                    .is_some_and(|out| out.contains("mod alpha") && !out.contains("orphan")),
                format!("expected direct orphan stripped under tests module, got {stripped:?}"),
            )
        }

        #[test]
        fn rejects_emptying_retained_orphan_container_with_child_suite_inline() -> TestResult {
            use super::super::run;

            let before = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} mod child { #[test] fn nested() {} } } }\n";
            let after = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { mod child { #[test] fn nested() {} } } }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == super::super::Status::Incomplete
                    && report
                        .outcome
                        .error()
                        .is_some_and(|msg| msg.contains("tests::orphan")),
                format!("expected retained inline orphan container rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_emptying_retained_orphan_container_with_child_suite_external() -> TestResult {
            use super::super::{Status, run};

            let lib = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests;\n";
            let before_tests =
                b"mod orphan { #[test] fn stale() {} mod child { #[test] fn nested() {} } }\n";
            let after_tests = b"mod orphan { mod child { #[test] fn nested() {} } }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", lib), ("src/tests.rs", before_tests)],
                &[("src/tests.rs", after_tests)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report
                        .outcome
                        .error()
                        .is_some_and(|msg| msg.contains("tests::orphan")),
                format!("expected retained external orphan container rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_reordering_inline_test_modules_without_orphan_deletion() -> TestResult {
            use super::super::{Status, run};

            let before = b"pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n#[cfg(test)] mod tests { mod alpha { #[test] fn a() {} } mod beta { #[test] fn b() {} } }\n";
            let after = b"pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n#[cfg(test)] mod tests { mod beta { #[test] fn b() {} } mod alpha { #[test] fn a() {} } }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report.outcome.error().is_some_and(|msg| {
                        msg.contains("unsupported changed declaration") && msg.contains("mod tests")
                    }),
                format!("expected non-orphan reorder rejection, got {report:?}"),
            )
        }

        #[test]
        fn rejects_adding_new_orphan_test_module() -> TestResult {
            use super::super::{Status, run};

            let before = b"pub fn alpha() -> u8 { 1 }\n";
            let after =
                b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn bad() {} } }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report
                        .outcome
                        .error()
                        .is_some_and(|msg| msg.contains("has no public owner")),
                format!("expected orphan owner error, got {report:?}"),
            )
        }

        #[test]
        fn rejects_unsupported_declaration_edit_alongside_orphan_deletion() -> TestResult {
            use super::super::{Status, run};

            let before = b"const LIMIT: u8 = 1;\npub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after = b"const LIMIT: u8 = 2;\npub fn alpha() -> u8 { 1 }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", before)],
                &[("src/lib.rs", after)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && report.outcome.error().is_some_and(|msg| {
                        msg.contains("unsupported changed declaration")
                            && msg.contains("const LIMIT")
                            && !msg.contains("mod tests")
                    }),
                format!("expected unsupported declaration error, got {report:?}"),
            )
        }

        #[test]
        fn selects_owner_when_adding_direct_item_to_external_test_file_alongside_orphan_deletion()
        -> TestResult {
            use super::super::{Status, run};

            let lib = b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests;\n";
            let before_tests =
                b"mod alpha { #[test] fn ok() {} }\nmod orphan { #[test] fn stale() {} }\n";
            let after_tests = b"const EXTRA: u8 = 1;\nmod alpha { #[test] fn ok() {} }\n";
            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", lib), ("src/tests.rs", before_tests)],
                &[("src/tests.rs", after_tests)],
            )?;
            let tools = foundation_only_tools();

            let report = run(None, Ok(root), &tools);

            ensure_ok(
                report.outcome.status() == Status::Incomplete
                    && matches!(
                        report.scope.as_slice(),
                        [only] if only.function.as_inner() == "alpha"
                    ),
                format!("expected external direct item to select alpha, got {report:?}"),
            )
        }

        #[test]
        fn returns_none_from_strip_admitted_orphans_on_unparseable_before() -> TestResult {
            use super::super::alloc::collections::BTreeSet;
            use super::super::{SuiteKey, strip_admitted_orphans};
            use crate::selection::source_targets_at;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[],
            )?;
            let project = default_project(&root);
            let targets = source_targets_at(&root, Path::new("src/lib.rs"), &project, &|path| {
                Ok(fs::read(root.join(path)).ok())
            })?;
            let Some(target) = targets.first() else {
                return Err("expected single target".into());
            };
            let deleted = BTreeSet::from([SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            )]);

            let stripped =
                strip_admitted_orphans("pub fn broken( {", "pub fn alpha() {}", target, &deleted);

            ensure_ok(
                stripped.is_none(),
                format!("expected None, got {stripped:?}"),
            )
        }

        #[test]
        fn returns_none_from_strip_admitted_orphans_on_unparseable_after() -> TestResult {
            use super::super::alloc::collections::BTreeSet;
            use super::super::{SuiteKey, strip_admitted_orphans};
            use crate::selection::source_targets_at;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[],
            )?;
            let project = default_project(&root);
            let targets = source_targets_at(&root, Path::new("src/lib.rs"), &project, &|path| {
                Ok(fs::read(root.join(path)).ok())
            })?;
            let Some(target) = targets.first() else {
                return Err("expected single target".into());
            };
            let deleted = BTreeSet::from([SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            )]);

            let stripped =
                strip_admitted_orphans("pub fn alpha() {}", "pub fn broken( {", target, &deleted);

            ensure_ok(
                stripped.is_none(),
                format!("expected None, got {stripped:?}"),
            )
        }

        #[test]
        fn returns_none_from_strip_admitted_orphans_on_external_test_support_target() -> TestResult
        {
            use super::super::alloc::collections::BTreeSet;
            use super::super::{SuiteKey, strip_admitted_orphans};
            use crate::selection::source_targets_at;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[
                    (
                        "src/lib.rs",
                        b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod test_support;\n",
                    ),
                    ("src/test_support.rs", b"pub fn helper() {}\n"),
                ],
                &[],
            )?;
            let project = default_project(&root);
            let targets =
                source_targets_at(&root, Path::new("src/test_support.rs"), &project, &|path| {
                    Ok(fs::read(root.join(path)).ok())
                })?;
            let Some(target) = targets.first() else {
                return Err("expected single test_support target".into());
            };
            let deleted = BTreeSet::from([SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            )]);

            let stripped = strip_admitted_orphans(
                "pub fn helper() {}",
                "pub fn helper() {}",
                target,
                &deleted,
            );

            ensure_ok(
                stripped.is_none(),
                format!("expected None, got {stripped:?}"),
            )
        }

        #[test]
        fn preserves_malformed_verus_out_of_line_suite_and_partial_nested_parent_during_strip()
        -> TestResult {
            use super::super::alloc::collections::BTreeSet;
            use super::super::{SuiteKey, strip_admitted_orphans};
            use crate::selection::source_targets_at;

            let (_temp, root) = arrange_git_repo(
                DEFAULT_MANIFEST,
                &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                &[],
            )?;
            let project = default_project(&root);
            let targets = source_targets_at(&root, Path::new("src/lib.rs"), &project, &|path| {
                Ok(fs::read(root.join(path)).ok())
            })?;
            let Some(target) = targets.first() else {
                return Err("expected single target".into());
            };
            let deleted = BTreeSet::from([SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["parent".to_owned(), "orphan".to_owned()],
            )]);
            let before = concat!(
                "#[cfg(test)] mod proptests;\n",
                "::vstd::prelude::verus! { fn broken() => }\n",
                "#[cfg(test)] mod tests { mod ext; mod parent { mod keep {} mod orphan { #[test] fn stale() {} } } }\n",
            );
            let after = concat!(
                "#[cfg(test)] mod proptests;\n",
                "::vstd::prelude::verus! { fn broken() => }\n",
                "#[cfg(test)] mod tests { mod ext; mod parent { mod keep {} } }\n",
            );

            let stripped = strip_admitted_orphans(before, after, target, &deleted);

            ensure_ok(
                stripped.as_deref().is_some_and(|out| {
                    out.contains("broken")
                        && out.contains("mod ext")
                        && out.contains("mod keep")
                        && !out.contains("orphan")
                }),
                format!("unexpected stripped output: {stripped:?}"),
            )
        }
    }

    mod driver_error {
        #[test]
        #[expect(
            clippy::expect_used,
            reason = "controlled invalid UTF-8 bytes and fixture mutant ID must succeed"
        )]
        fn displays_context_and_source_chain_without_duplication() {
            use super::super::{AttributionFailure, DriverError};
            use crate::execution::ExecutionError;
            use crate::mutation::MutantId;
            use core::error::Error as _;
            use core::str;
            use std::io;
            use std::path::PathBuf;

            let bytes = [u8::MAX];
            let source = str::from_utf8(&bytes).expect_err("invalid utf8 byte must fail");
            let err = DriverError::InvalidUtf8 {
                path: PathBuf::from("README.md"),
                source,
            };
            assert_eq!(err.to_string(), "README.md contains invalid UTF-8");
            assert!(err.source().is_some());
            let chain = crate::format_error_chain(&err);
            assert!(chain.starts_with("README.md contains invalid UTF-8: "));
            assert_eq!(chain.matches("contains invalid UTF-8").count(), 1);

            let id = MutantId::try_new(String::from("M1")).expect("valid fixture mutant ID");
            let wrapped = DriverError::ResultAttributionFailed {
                failures: vec![AttributionFailure::Missing(vec![id])],
                source: Some(Box::new(ExecutionError::Io(io::Error::other(
                    "interrupted",
                )))),
            };
            assert_eq!(
                crate::format_error_chain(&wrapped),
                "missing mutation results for [M1]: interrupted"
            );
        }
    }

    mod attribution_failure {
        mod fmt {
            mod display {
                mod fmt {
                    #![expect(
                        clippy::expect_used,
                        reason = "fixed valid mutant IDs construct attribution failure fixtures"
                    )]
                    use crate::driver::{AttributionFailure, fmt_attribution_failures};
                    use crate::mutation::MutantId;

                    #[test]
                    fn renders_every_attribution_failure_variant() {
                        let first = MutantId::try_new("m-1".to_owned()).expect("valid id");
                        let second = MutantId::try_new("m-2".to_owned()).expect("valid id");
                        let cases = [
                            (
                                AttributionFailure::Duplicate(first.clone()),
                                "duplicate mutation result m-1",
                            ),
                            (
                                AttributionFailure::Missing(vec![first.clone(), second.clone()]),
                                "missing mutation results for [m-1, m-2]",
                            ),
                            (
                                AttributionFailure::PolicyContradictedByTest(first.clone()),
                                "new equivalence policy for m-1 is contradicted by a test failure",
                            ),
                            (
                                AttributionFailure::PolicyLintMissing(vec![
                                    first.clone(),
                                    second.clone(),
                                ]),
                                "new equivalence policy for m-1, m-2 did not produce its named lint",
                            ),
                            (
                                AttributionFailure::PolicyRejectedBeforeTests(first),
                                "new equivalence policy for m-1 cannot be verified because the mutant was rejected before tests",
                            ),
                            (
                                AttributionFailure::Unexpected(second),
                                "unexpected mutation result m-2",
                            ),
                        ];
                        for item in &cases {
                            assert_eq!(item.0.to_string(), item.1);
                        }
                        let expected_joined = cases
                            .iter()
                            .map(|&(_, expected)| expected)
                            .collect::<Vec<_>>()
                            .join("; ");
                        let failures: Vec<_> = cases.into_iter().map(|(item, _)| item).collect();
                        assert_eq!(fmt_attribution_failures(&failures), expected_joined);
                    }
                }
            }
        }
    }

    mod owner_key {
        mod ord {
            mod cmp {
                #![expect(
                    clippy::expect_used,
                    reason = "fixed valid identifiers construct OwnerKey fixtures"
                )]
                use super::super::super::super::OwnerKey;
                use crate::selection::FunctionIdentity;
                use crate::workspace::{
                    PackageName, SourcePath, TargetKey, TargetKind, TargetName,
                };
                use core::cmp::Ordering;

                fn owner_key(pkg: &str, file: &str, identity: &str) -> OwnerKey {
                    OwnerKey {
                        target: TargetKey::new(
                            PackageName::try_new(pkg.to_owned()).expect("package"),
                            TargetKind::Lib,
                            TargetName::try_new(pkg.to_owned()).expect("target"),
                        ),
                        file: SourcePath::try_new(file.to_owned()).expect("source path"),
                        identity: FunctionIdentity::try_new(identity.to_owned())
                            .expect("function identity"),
                    }
                }

                #[test]
                fn orders_by_target_key_before_file_and_identity() {
                    let first = owner_key("alpha", "src/z.rs", "z_fn");
                    let second = owner_key("beta", "src/a.rs", "a_fn");

                    assert_eq!(first.cmp(&second), Ordering::Less);
                }

                #[test]
                fn orders_file_component_wise_when_identity_reverses() {
                    let nested = owner_key("sample", "src/foo/bar.rs", "z_fn");
                    let sibling = owner_key("sample", "src/foo.rs", "a_fn");

                    assert_eq!(nested.cmp(&sibling), Ordering::Less);
                }

                #[test]
                fn breaks_equal_target_and_file_ties_by_identity() {
                    let first = owner_key("sample", "src/lib.rs", "a_fn");
                    let second = owner_key("sample", "src/lib.rs", "z_fn");

                    assert_eq!(first.cmp(&second), Ordering::Less);
                }
            }
        }

        mod partial_ord {
            mod partial_cmp {
                #![expect(
                    clippy::expect_used,
                    reason = "fixed valid identifiers construct OwnerKey fixtures"
                )]
                use super::super::super::super::OwnerKey;
                use crate::selection::FunctionIdentity;
                use crate::workspace::{
                    PackageName, SourcePath, TargetKey, TargetKind, TargetName,
                };
                use core::cmp::Ordering;

                #[test]
                fn agrees_with_total_ord_for_nested_and_sibling_paths() {
                    let target = TargetKey::new(
                        PackageName::try_new(String::from("sample")).expect("package"),
                        TargetKind::Lib,
                        TargetName::try_new(String::from("sample")).expect("target"),
                    );
                    let nested = OwnerKey {
                        target: target.clone(),
                        file: SourcePath::try_new(String::from("src/foo/bar.rs"))
                            .expect("nested path"),
                        identity: FunctionIdentity::try_new(String::from("z_fn"))
                            .expect("nested identity"),
                    };
                    let sibling = OwnerKey {
                        target,
                        file: SourcePath::try_new(String::from("src/foo.rs"))
                            .expect("sibling path"),
                        identity: FunctionIdentity::try_new(String::from("a_fn"))
                            .expect("sibling identity"),
                    };

                    assert_eq!(nested.partial_cmp(&sibling), Some(Ordering::Less));
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod function_selector {
        mod try_new {
            use super::super::super::{FunctionSelector, FunctionSelectorError};
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn accepts_non_empty_and_rejects_empty_components(
                    file in "[a-zA-Z0-9_./:-]{1,12}",
                    identity in "[a-zA-Z0-9_:<> ]{1,12}",
                ) {
                    prop_assert_eq!(
                        FunctionSelector::try_new("", ""),
                        Err(FunctionSelectorError::EmptyFile)
                    );
                    prop_assert_eq!(
                        FunctionSelector::try_new("", &identity),
                        Err(FunctionSelectorError::EmptyFile)
                    );
                    prop_assert_eq!(
                        FunctionSelector::try_new(&file, ""),
                        Err(FunctionSelectorError::EmptyIdentity)
                    );
                    let selector = FunctionSelector::try_new(&file, &identity);
                    prop_assert_eq!(
                        selector.map(|item| (item.file(), item.identity())),
                        Ok((file.as_str(), identity.as_str()))
                    );
                }
            }
        }

        mod file {
            #![expect(
                clippy::expect_used,
                reason = "generated selector components are non-empty"
            )]
            use super::super::super::FunctionSelector;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn echoes_supplied_file(
                    file in "[a-zA-Z0-9_./:-]{1,12}",
                    identity in "[a-zA-Z0-9_:<> ]{1,12}",
                ) {
                    let selector = FunctionSelector::try_new(&file, &identity).expect("valid selector");
                    prop_assert_eq!(selector.file(), file.as_str());
                }
            }
        }

        mod identity {
            #![expect(
                clippy::expect_used,
                reason = "generated selector components are non-empty"
            )]
            use super::super::super::FunctionSelector;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn echoes_supplied_identity(
                    file in "[a-zA-Z0-9_./:-]{1,12}",
                    identity in "[a-zA-Z0-9_:<> ]{1,12}",
                ) {
                    let selector = FunctionSelector::try_new(&file, &identity).expect("valid selector");
                    prop_assert_eq!(selector.identity(), identity.as_str());
                }
            }
        }
    }

    mod function_selectors {
        mod single {
            #![expect(
                clippy::expect_used,
                reason = "generated selector components are non-empty"
            )]
            use super::super::super::{FunctionSelector, FunctionSelectors};
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn preserves_the_single_selector(
                    file in "src/[a-z]{1,6}\\.rs",
                    identity in "[a-z]{1,6}::[a-z]{1,6}",
                ) {
                    let selector = FunctionSelector::try_new(&file, &identity).expect("valid selector");
                    let set = FunctionSelectors::single(selector);
                    prop_assert_eq!(set.iter().collect::<Vec<_>>(), vec![selector]);
                }
            }
        }

        mod insert {
            #![expect(
                clippy::expect_used,
                reason = "generated selector components are non-empty"
            )]
            use super::super::super::{BTreeSet, FunctionSelector, FunctionSelectors};
            use proptest::collection::vec as prop_vec;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn matches_btree_set_membership_and_rejects_first_and_rest_duplicates(
                    first in ("src/[b-d]{1,3}\\.rs", "[a-d]{1,4}"),
                    more in prop_vec(("src/[b-d]{1,3}\\.rs", "[a-d]{1,4}"), 0..6),
                ) {
                    let first_sel = FunctionSelector::try_new(&first.0, &first.1).expect("valid");
                    let guaranteed_low = FunctionSelector::try_new("src/a.rs", "aaa").expect("valid");
                    let guaranteed_high = FunctionSelector::try_new("src/z.rs", "zzz").expect("valid");
                    let mut set = FunctionSelectors::single(first_sel);
                    let mut reference = BTreeSet::from([first_sel]);
                    for pair in &more {
                        let sel = FunctionSelector::try_new(&pair.0, &pair.1).expect("valid");
                        prop_assert_eq!(set.insert(sel), reference.insert(sel));
                    }
                    prop_assert_eq!(set.insert(guaranteed_low), reference.insert(guaranteed_low));
                    prop_assert_eq!(set.insert(guaranteed_high), reference.insert(guaranteed_high));
                    prop_assert!(!set.insert(guaranteed_low));
                    prop_assert!(!set.insert(guaranteed_high));
                    prop_assert!(!set.insert(first_sel));
                    let observed: Vec<_> = set.iter().collect();
                    let expected: Vec<_> = reference.into_iter().collect();
                    prop_assert_eq!(observed, expected);
                }
            }
        }

        mod iter {
            #![expect(
                clippy::expect_used,
                reason = "generated selector components are non-empty"
            )]
            use super::super::super::{BTreeSet, FunctionSelector, FunctionSelectors};
            use proptest::collection::vec as prop_vec;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn yields_complete_sorted_unique_set_regardless_of_insertion_order(
                    first in ("src/[a-d]{1,3}\\.rs", "[a-d]{1,4}"),
                    more in prop_vec(("src/[a-d]{1,3}\\.rs", "[a-d]{1,4}"), 0..8),
                ) {
                    let first_sel = FunctionSelector::try_new(&first.0, &first.1).expect("valid");
                    let extra_high = FunctionSelector::try_new("src/z.rs", "zzz").expect("valid");
                    let mut forward = FunctionSelectors::single(first_sel);
                    let mut reverse = FunctionSelectors::single(first_sel);
                    let mut expected_set = BTreeSet::from([first_sel, extra_high]);
                    for pair in &more {
                        let sel = FunctionSelector::try_new(&pair.0, &pair.1).expect("valid");
                        let _fwd = forward.insert(sel);
                        let _ref = expected_set.insert(sel);
                    }
                    let _fwd_hi = forward.insert(extra_high);
                    let _rev_hi = reverse.insert(extra_high);
                    for pair in more.iter().rev() {
                        let sel = FunctionSelector::try_new(&pair.0, &pair.1).expect("valid");
                        let _rev = reverse.insert(sel);
                    }
                    let expected: Vec<_> = expected_set.into_iter().collect();
                    prop_assert_eq!(&forward, &reverse);
                    prop_assert_eq!(forward.iter().collect::<Vec<_>>(), expected.clone());
                    prop_assert_eq!(reverse.iter().collect::<Vec<_>>(), expected);
                }
            }
        }
    }

    mod execution_mode {
        mod default {
            use super::super::super::ExecutionMode;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 8, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn always_enables_coverage_and_mutation(_seed in any::<u8>()) {
                    prop_assert_eq!(
                        ExecutionMode::default(),
                        ExecutionMode::Coverage {
                            fail_fast: false,
                            jobs: None,
                            then_mutate: true,
                        }
                    );
                }
            }
        }

        mod runs_mutation {
            use super::super::super::ExecutionMode;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            const MAX_JOBS: usize = 8;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn matches_mode_variant_across_worker_settings(
                    fail_fast in any::<bool>(),
                    jobs in 0..MAX_JOBS,
                    then_mutate in any::<bool>(),
                ) {
                    let workers = NonZeroUsize::new(jobs);
                    let coverage = ExecutionMode::Coverage {
                        fail_fast,
                        jobs: workers,
                        then_mutate,
                    };
                    let fast = ExecutionMode::FastTests {
                        fail_fast,
                        jobs: workers,
                    };
                    let mutation_only = ExecutionMode::MutationOnly { jobs: workers };
                    prop_assert_eq!(coverage.runs_mutation(), then_mutate);
                    prop_assert!(!fast.runs_mutation());
                    prop_assert!(mutation_only.runs_mutation());
                }
            }
        }
    }

    mod verify_with_options {
        #![expect(
            clippy::expect_used,
            reason = "test assertions construct valid fixture selectors"
        )]
        use super::super::{
            ExecutionMode, FunctionSelector, FunctionSelectors, Request, Verification,
            verify_with_options,
        };
        use proptest::prelude::*;
        use proptest::test_runner::FileFailurePersistence;

        proptest! {
            #![proptest_config(ProptestConfig { cases: 8, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
            #[test]
            fn records_scope_request_metadata_across_modes(
                name in "fn_[a-z]{1,6}",
                other in "fn_[a-z]{1,6}",
                coverage in any::<bool>(),
                mutate in any::<bool>(),
            ) {
                use crate::execution::ExecutionError;
                use std::io;
                let tools = Verification {
                    inventory: |_| Ok(Vec::new()),
                    foundation: |_, _| Ok(Vec::new()),
                    evaluate: |_, _, _, _, _, _| Err(ExecutionError::Io(io::Error::other("unused"))),
                };
                let mode = match (coverage, mutate) {
                    (true, then_mutate) => ExecutionMode::Coverage {
                        fail_fast: false,
                        jobs: None,
                        then_mutate,
                    },
                    (false, false) => ExecutionMode::FastTests {
                        fail_fast: false,
                        jobs: None,
                    },
                    (false, true) => ExecutionMode::MutationOnly { jobs: None },
                };
                let all_rep = verify_with_options(&Request::AllFunctions, mode, Err("no repo".to_owned()), &tools);
                prop_assert_eq!(all_rep.scope_request, Some(super::super::ScopeRequest::AllFunctions));
                prop_assert_eq!(all_rep.outcome.error(), Some("no repo"));
                let blank_rep = verify_with_options(&Request::AllFunctions, mode, Err(" \t ".to_owned()), &tools);
                prop_assert_eq!(blank_rep.outcome.error(), Some("verification failed"));
                let missing_dir = tempfile::tempdir()
                    .expect("scratch dir")
                    .path()
                    .join(&name);
                let missing_rep =
                    verify_with_options(&Request::AllFunctions, mode, Ok(missing_dir), &tools);
                prop_assert_eq!(missing_rep.outcome.status(), super::super::Status::Incomplete);
                prop_assert!(missing_rep.outcome.error().is_some());
                let diff_rep = verify_with_options(&Request::Diff(Some(&name)), mode, Err("no repo".to_owned()), &tools);
                prop_assert_eq!(diff_rep.selection.as_str(), name.as_str());
                let fn_rep = verify_with_options(
                    &Request::Functions(FunctionSelectors::single(
                        FunctionSelector::try_new("src/lib.rs", &name).expect("valid selector"),
                    )),
                    mode,
                    Err("no repo".to_owned()),
                    &tools,
                );
                prop_assert_eq!(
                    fn_rep.scope_request,
                    Some(super::super::ScopeRequest::Function {
                        file: "src/lib.rs".to_owned(),
                        function: name.clone(),
                    })
                );

                let mut multi = FunctionSelectors::single(
                    FunctionSelector::try_new("src/b.rs", &other).expect("valid selector"),
                );
                let inserted = multi.insert(
                    FunctionSelector::try_new("src/a.rs", &name).expect("valid selector"),
                );
                prop_assert!(inserted);
                let multi_rep = verify_with_options(
                    &Request::Functions(multi),
                    mode,
                    Err("no repo".to_owned()),
                    &tools,
                );
                let has_two = matches!(
                    &multi_rep.scope_request,
                    Some(super::super::ScopeRequest::Functions { functions }) if functions.len() == 2
                );
                prop_assert!(has_two);
                let expected_selection = format!("{name} in src/a.rs, {other} in src/b.rs");
                prop_assert_eq!(multi_rep.selection, expected_selection);
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 2, max_shrink_iters: 0, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
            #[test]
            fn resolves_generated_batched_workspace_scopes(
                first in "alpha_[a-z]{1,5}",
                second in "beta_[a-z]{1,5}",
                type_suffix in "[A-Z][a-z]{1,5}",
            ) {
                let checked = super::super::test_support::batched_named_property(
                    &first,
                    &second,
                    &format!("Box{type_suffix}"),
                );
                prop_assert!(checked.is_ok(), "{checked:#?}");
            }

            #[test]
            fn preserves_superseded_status_across_journal_failures(
                marker in "edit_[a-z]{1,6}",
            ) {
                let checked =
                    super::super::test_support::superseded_with_failed_journal_via_verify_with_options(
                        &marker,
                    );
                prop_assert!(checked.is_ok(), "{checked:#?}");
            }

            #[test]
            fn records_capture_time_supersession_and_preserves_incomplete_errors(
                marker in "edit_[a-z]{1,6}",
                file_stem in "[a-z]{1,6}",
                id_stem in "[a-z][a-z0-9-]{0,6}",
            ) {
                use super::super::tests::run::{DEFAULT_MANIFEST, arrange_git_repo};
                use super::super::{
                    CheckoutFailure, DriverError, ExecutionMode, FoundationError, MutantReport,
                    PendingEvidence, Request, RunReport, SkipReason, SkippedFile, Status,
                    Verification, finalize_incomplete_outcome, foreground_with_capture,
                };
                use crate::execution::ExecutionError;
                use crate::mutation::MutantId;
                use crate::selection::FunctionIdentity;
                use crate::workspace::SourcePath;
                use crate::{CheckEvidence, format_error_chain};
                use std::io;
                use std::path::PathBuf;

                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", b"pub fn alpha() -> i32 { 1 }\n")],
                    &[("src/lib.rs", b"pub fn alpha() -> i32 { 2 }\n")],
                )
                .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let tools = Verification {
                    inventory: |_| Ok(Vec::new()),
                    foundation: |_, _| Err(FoundationError::runner(io::Error::other("unused"))),
                    evaluate: |_, _, _, _, _, _| {
                        Err(ExecutionError::Io(io::Error::other("unused")))
                    },
                };
                let request = Request::Diff(None);
                let mut report = RunReport::for_request(&request);
                foreground_with_capture(
                    &root,
                    &request,
                    ExecutionMode::MutationOnly { jobs: None },
                    &tools,
                    &mut report,
                    |_, _, _| Err(CheckoutFailure::Superseded(marker.clone())),
                )
                .map_err(|error| TestCaseError::fail(error.to_string()))?;
                prop_assert_eq!(report.outcome.status(), Status::Superseded);
                prop_assert_eq!(report.outcome.evidence(), None);
                prop_assert_eq!(report.working_tree, None);
                prop_assert_eq!(report.events, None);
                prop_assert!(
                    report
                        .outcome
                        .error()
                        .is_some_and(|msg| msg.contains(&marker))
                );

                let skipped = vec![SkippedFile {
                    path: PathBuf::from(format!("{file_stem}.md")),
                    reason: SkipReason::AuxiliaryNonRustFile,
                }];
                let mut valid_pending = PendingEvidence::default();
                valid_pending.skipped.clone_from(&skipped);
                let mut incomplete_report = RunReport::for_request(&request);
                let returned = finalize_incomplete_outcome(
                    &mut incomplete_report,
                    valid_pending,
                    DriverError::NoSelectedWork,
                );
                prop_assert!(matches!(returned, DriverError::NoSelectedWork));
                prop_assert_eq!(
                    incomplete_report
                        .outcome
                        .evidence()
                        .map(|ev| ev.skipped.as_slice()),
                    Some(skipped.as_slice())
                );

                let duplicate = MutantReport {
                    detail: serde_json::json!("verus rejected"),
                    evidence: CheckEvidence::Proof,
                    file: SourcePath::try_new("src/lib.rs".to_owned()).expect("path"),
                    function: FunctionIdentity::try_new("pkg::f".to_owned()).expect("fn"),
                    id: MutantId::try_new(id_stem.clone()).expect("id"),
                    location: None,
                    original: ">".to_owned(),
                    replacement: ">=".to_owned(),
                };
                let mut bad_pending = PendingEvidence::default();
                bad_pending.verification.mutants = vec![duplicate.clone(), duplicate];
                let mut bad_report = RunReport::for_request(&request);
                let combined = finalize_incomplete_outcome(
                    &mut bad_report,
                    bad_pending,
                    DriverError::NoSelectedWork,
                );
                let chain = format_error_chain(&combined);
                prop_assert!(chain.contains(&format_error_chain(&DriverError::NoSelectedWork)));
                prop_assert!(chain.contains(&id_stem));
            }

            #[test]
            fn filters_invalid_witness_before_retention_for_generated_mutants(
                bad_id in "bad-[a-z]{1,5}",
                good_id in "good-[a-z]{1,5}",
                bad_num in any::<i32>(),
            ) {
                use super::super::alloc::sync::Arc;
                use super::super::{BTreeMap, MutationCampaign, Observation, Planned, results};
                use crate::mutation::{Candidate, Challenge, MutantId};
                use crate::selection::{ClientPrefixes, FunctionIdentity};
                use crate::workspace::{PackageName, SourcePath, TargetKind, TargetName};
                use crate::{CheckEvidence, EditSpan, SourceSubstitution};
                use serde_json::json;

                let file = SourcePath::try_new("src/lib.rs".to_owned()).expect("path");
                let pkg = PackageName::try_new("pkg".to_owned()).expect("pkg");
                let tgt = TargetName::try_new("pkg".to_owned()).expect("tgt");
                let func = FunctionIdentity::try_new("pkg::f".to_owned()).expect("fn");
                let pfx = ClientPrefixes::from_contract::<&str, _>(&[], &["f"]).expect("pfx");
                let mk_planned = |id: &str| {
                    let mid = MutantId::try_new(id.to_owned()).expect("mid");
                    let planned = Planned {
                        challenge: Challenge {
                            candidate: Candidate {
                                campaign: MutationCampaign::Rust,
                                file: file.clone(),
                                function: None,
                                id: mid.clone(),
                                package: pkg.clone(),
                                substitution: Arc::new(
                                    SourceSubstitution::try_new(
                                        EditSpan::try_new(0, 1).expect("span"),
                                        ">".to_owned(),
                                        ">=".to_owned(),
                                    )
                                    .expect("sub"),
                                ),
                            },
                            external_property: None,
                            external_unit: None,
                            property_prefixes: vec![pfx.property().clone()],
                            target_kind: TargetKind::Lib,
                            target_name: tgt.clone(),
                            unit_prefixes: vec![pfx.unit().clone()],
                            verus_verified: false,
                        },
                        function: func.clone(),
                        requires_lint: false,
                    };
                    (mid, planned)
                };
                let (good_mid, good_planned) = mk_planned(&good_id);
                let (bad_mid, bad_planned) = mk_planned(&bad_id);
                let plan = BTreeMap::from([
                    (good_mid.clone(), good_planned),
                    (bad_mid.clone(), bad_planned),
                ]);
                let observations = vec![
                    Observation {
                        detail: json!("verus rejected"),
                        evidence: CheckEvidence::Proof,
                        id: good_mid.clone(),
                    },
                    Observation {
                        detail: json!(bad_num),
                        evidence: CheckEvidence::Proof,
                        id: bad_mid,
                    },
                ];
                let sources = BTreeMap::from([(file, ">\n".to_owned())]);
                let mut retained = Vec::new();
                let outcome = results(plan, observations, &sources, Ok(()), &mut retained);
                prop_assert!(outcome.is_err());
                let err_text = outcome.expect_err("invalid witness must fail").to_string();
                prop_assert!(err_text.contains(&bad_id));
                prop_assert_eq!(retained.len(), 1);
                prop_assert_eq!(retained.first().map(|row| &row.id), Some(&good_mid));
            }
        }
    }

    mod verify {
        use proptest::prelude::*;
        use proptest::test_runner::FileFailurePersistence;
        proptest! {
            #![proptest_config(ProptestConfig { cases: 2, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
            #[test]
            fn retains_the_exact_source_and_verdict(name in "item_[a-z]{1,6}") {
                for closed in [true,false] {
                    let checked=super::super::test_support::named_request(&name,closed);
                    prop_assert!(checked.is_ok(),"{checked:#?}");
                }
            }
        }
    }

    mod run {
        use super::super::{git_command, regression_paths, test_support};
        use proptest::prelude::*;
        use proptest::test_runner::FileFailurePersistence;
        use std::{fs, path::PathBuf};

        proptest! {
            #![proptest_config(ProptestConfig { cases: 2, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
            #[test]
            fn checks_the_effective_binding_for_each_type(name in "Local[A-Z][a-z]{1,5}") {
                let checked = test_support::nominal_changes(&name);
                prop_assert!(checked.is_ok(), "{checked:#?}");
            }

            #[test]
            fn binds_declarations_for_each_generated_owner(
                suffix in "[a-z]{1,8}", verified_first in any::<bool>(), invalid in 128..=u8::MAX
            ) {
                let outcome = test_support::declarations(&format!("read_{suffix}"), verified_first, invalid);
                prop_assert!(outcome.is_ok(), "{outcome:#?}");
            }

            #[test]
            fn qualifies_multi_hop_module_routers_for_each_name(name in "hop_[a-z]{1,6}") {
                let outcome = test_support::nested_module_routers(&name);
                prop_assert!(outcome.is_ok(), "{outcome:#?}");
            }

            #[test]
            fn projects_nested_regression_paths(directory in "[a-z]{1,8}", name in "[a-z]{1,8}") {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path().canonicalize()?;
                prop_assert!(git_command(&root).arg("init").output()?.status.success());
                fs::create_dir_all(root.join(format!("src/{directory}")))?;
                fs::write(root.join(format!("src/{directory}/{name}.rs")), "")?;
                let project = serde_json::json!({
                    "workspace_members": ["root"],
                    "packages": [{"id": "root", "manifest_path": root.join("Cargo.toml"), "targets": []}]
                });
                let paths = regression_paths(&root, &project)
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let mut expected = [
                    PathBuf::from("proptest-regressions/lib.txt"),
                    PathBuf::from(format!("proptest-regressions/{directory}/{name}.txt")),
                ];
                expected.sort();
                prop_assert_eq!(paths, expected);
                fs::create_dir_all(root.join(format!("custom/{directory}")))?;
                fs::write(root.join("custom/lib.rs"), "")?;
                fs::write(root.join(format!("custom/{directory}/alt_{name}.rs")), "")?;
                fs::write(root.join("build.rs"), "")?;
                fs::write(root.join("demo.rs"), "")?;
                let custom_project = serde_json::json!({
                    "workspace_members": ["root"],
                    "packages": [{
                        "id": "root",
                        "manifest_path": root.join("Cargo.toml"),
                        "features": {"default": [], "fuzz": []},
                        "targets": [
                            {"kind": ["lib"], "src_path": root.join("src/../custom/lib.rs")},
                            {"kind": ["custom-build"], "src_path": root.join("build.rs")},
                            {"kind": ["bin"], "src_path": root.join("demo.rs"), "required-features": ["fuzz"], "test": false},
                        ],
                    }]
                });
                let custom_paths = regression_paths(&root, &custom_project)
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let expected_custom =
                    PathBuf::from(format!("proptest-regressions/{directory}/alt_{name}.txt"));
                let unexpected_sibling = PathBuf::from(format!(
                    "custom/{directory}/alt_{name}.proptest-regressions"
                ));
                prop_assert!(custom_paths.contains(&expected_custom));
                prop_assert!(!custom_paths.contains(&PathBuf::from("build.proptest-regressions")));
                prop_assert!(!custom_paths.contains(&PathBuf::from("demo.proptest-regressions")));
                prop_assert!(!custom_paths.contains(&unexpected_sibling));
            }

            #[test]
            fn checks_file_presence_and_nominal_drift(input in prop_oneof![
                4 => Just(("lib".to_owned(), None)),
                1 => ("[a-z][a-z0-9_]{0,14}", "[A-Z][a-zA-Z0-9]{0,14}".prop_map(|suffix| Some(format!("Record{suffix}")))),
            ]) {
                let (path, record) = input;
                let result = test_support::nominal_presence(&path, record.as_deref());
                prop_assert!(result.is_ok(), "{result:#?}");
            }

        }

        proptest! {
            // Each generated case builds and runs RTI in scratch repositories.
            #![proptest_config(ProptestConfig { cases: 2, max_shrink_iters: 0, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]

            #[test]
            fn evidence_is_attributed_to_the_working_function(
                suffix in "[a-z]{1,8}", threshold in any::<u8>(),
            ) {
                for closed in [true, false] {
                    let result = test_support::campaign(&format!("read_{suffix}"), threshold, closed);
                    prop_assert!(result.is_ok(), "{result:#?}");
                }
            }

            #[test]
            fn skips_generated_non_workspace_manifest_in_scope(name in "extra_[a-z]{1,6}") {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};

                let rel = format!("{name}/Cargo.toml");
                let nested = format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                    &[(rel.as_str(), nested.as_bytes())],
                )
                .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;

                let scoped = scope(&root, &comparison, &default_project(&root))
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;

                prop_assert!(scoped.owners.is_empty());
                prop_assert!(scoped.skipped.iter().any(|row| row.path.as_os_str() == rel.as_str()));
            }

            #[test]
            fn skips_generated_non_production_rust_file_in_scope(name in "it_[a-z]{1,6}") {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};

                let rel = format!("tests/{name}.rs");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                    &[(rel.as_str(), b"#[test]\nfn smoke() {}\n")],
                )
                .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;

                let scoped = scope(&root, &comparison, &default_project(&root))
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;

                prop_assert!(scoped.owners.is_empty());
                prop_assert!(scoped.skipped.iter().any(|row| row.path.as_os_str() == rel.as_str()));
            }

            #[test]
            fn leaves_foundation_checks_empty_when_journal_record_fails_for_generated_struct(
                suffix in "[A-Z][a-z]{1,6}",
            ) {
                let checked = super::super::tests::run::check_foundation_record_order(&format!(
                    "Added{suffix}"
                ));
                prop_assert!(checked.is_ok(), "{checked:#?}");
            }

            #[test]
            fn rejects_generated_orphaned_src_rust_file_in_scope(name in "orphan_[a-z]{1,6}") {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let rel = format!("src/{name}.rs");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                    &[(rel.as_str(), b"pub fn detached() -> u8 { 1 }\n")],
                )
                .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                prop_assert!(matches!(&result, Err(DriverError::Workspace(_))));
            }

            #[test]
            fn rejects_generated_non_utf8_orphaned_src_rust_file_in_scope(
                name in "bad_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let rel = format!("src/{name}.rs");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                    &[(rel.as_str(), b"\xff")],
                )
                .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let is_utf8 = matches!(
                    &result,
                    Err(DriverError::InvalidUtf8 { path, source })
                        if path.as_os_str() == rel.as_str() && !source.to_string().is_empty()
                );
                prop_assert!(is_utf8, "expected InvalidUtf8 for {rel}");
            }

            #[test]
            fn rejects_malformed_metadata_for_generated_nested_manifest_change(
                minor in 2..u8::MAX,
            ) {
                use super::super::tests::run::{DEFAULT_MANIFEST, arrange_git_repo};
                use super::super::{Checkout, DriverError, scope};

                let updated = format!(
                    "[package]\nname = \"sub\"\nversion = \"0.{minor}.0\"\nedition = \"2024\"\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[
                        ("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n"),
                        (
                            "sub/Cargo.toml",
                            b"[package]\nname = \"sub\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
                        ),
                    ],
                    &[("sub/Cargo.toml", updated.as_bytes())],
                )
                .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;

                let result = scope(&root, &comparison, &serde_json::json!({}));

                prop_assert!(matches!(&result, Err(DriverError::Workspace(_))));
            }

            #[test]
            fn rejects_malformed_metadata_for_generated_manifest_change(
                minor in 2..u8::MAX,
            ) {
                use super::super::tests::run::{DEFAULT_MANIFEST, arrange_git_repo};
                use super::super::{Checkout, DriverError, scope};

                let updated = format!(
                    "[package]\nname = \"trial\"\nversion = \"0.{minor}.0\"\nedition = \"2024\"\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                    &[("Cargo.toml", updated.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &serde_json::json!({}));

                prop_assert!(matches!(&result, Err(DriverError::Workspace(_))));
            }

            #[test]
            fn rejects_generated_non_utf8_before_rust_source(owner in "owner_[a-z]{1,6}") {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let valid = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let mut invalid = valid.as_bytes().to_vec();
                invalid.push(u8::MAX);
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", &invalid)],
                    &[("src/lib.rs", valid.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let is_utf8 = matches!(
                    &result,
                    Err(DriverError::InvalidUtf8 { path, source })
                        if path.as_os_str() == "src/lib.rs" && !source.to_string().is_empty()
                );
                prop_assert!(is_utf8, "expected InvalidUtf8 for src/lib.rs");
            }

            #[test]
            fn rejects_generated_invalid_verus_metadata(owner in "owner_[a-z]{1,6}") {
                use super::super::tests::run::{DEFAULT_MANIFEST, arrange_git_repo};
                use super::super::{Checkout, DriverError, scope};

                let before = format!("vstd::prelude::verus! {{ pub fn {owner}() -> u8 {{ 1 }} }}\n");
                let after = format!(
                    "pub struct Added;\nvstd::prelude::verus! {{ pub fn {owner}() -> u8 {{ 2 }} }}\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let project = serde_json::json!({
                    "workspace_members": ["trial"],
                    "target_directory": root.join("target"),
                    "packages": [{
                        "id": "trial",
                        "name": "trial",
                        "manifest_path": root.join("Cargo.toml"),
                        "metadata": {"verus": {"verify": "invalid"}},
                        "targets": [{
                            "name": "trial",
                            "kind": ["lib"],
                            "src_path": root.join("src/lib.rs"),
                            "test": true
                        }]
                    }]
                });

                let result = scope(&root, &comparison, &project);

                prop_assert!(matches!(&result, Err(DriverError::Foundation(_))));
            }

            #[test]
            fn rejects_generated_unnormalized_root_prefix(owner in "owner_[a-z]{1,6}") {
                use super::super::tests::run::{DEFAULT_MANIFEST, arrange_git_repo};
                use super::super::{Checkout, DriverError, scope};

                let before = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let after = format!("pub struct Added;\npub fn {owner}() -> u8 {{ 1 }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let project = serde_json::json!({
                    "workspace_members": ["trial"],
                    "packages": [{
                        "id": "trial",
                        "name": "trial",
                        "manifest_path": root.join("Cargo.toml"),
                        "targets": [{
                            "name": "trial",
                            "kind": ["lib"],
                            "src_path": root.join("src/lib.rs")
                        }]
                    }]
                });
                let unnormalized = root.join("src/..");

                let result = scope(&unnormalized, &comparison, &project);

                prop_assert!(matches!(&result, Err(DriverError::StripPrefix(_))));
            }

            #[test]
            fn rejects_generated_non_utf8_before_source_in_nominal_check(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{DEFAULT_MANIFEST, arrange_git_repo};
                use super::super::{Checkout, DriverError, Journal, nominal_check};
            use crate::declaration::QualifiedDeclaration;

                let valid = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let mut invalid = valid.as_bytes().to_vec();
                invalid.push(u8::MAX);
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", &invalid)],
                    &[("src/lib.rs", valid.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let journal_dir = root.join("target/journal");
                fs::create_dir_all(&journal_dir)?;
                let journal = Journal::create(&journal_dir, checkout.tree())?;
                let declarations = [QualifiedDeclaration {
                external_test: false,
                path: PathBuf::from("src/lib.rs"),
            }];

                let result = nominal_check(
                    &checkout,
                    &comparison,
                    &declarations,
                    &journal,
                    &serde_json::json!({}),
                );

                prop_assert!(
                    matches!(&result, Err(DriverError::InvalidUtf8 { path, source }) if path.as_os_str() == "src/lib.rs" && !source.to_string().is_empty()),
                    "expected InvalidUtf8, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_non_utf8_after_source_in_nominal_check(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{DEFAULT_MANIFEST, arrange_git_repo};
                use super::super::{Checkout, DriverError, Journal, nominal_check};
            use crate::declaration::QualifiedDeclaration;

                let valid = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let mut invalid = valid.as_bytes().to_vec();
                invalid.push(u8::MAX);
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", valid.as_bytes())],
                    &[("src/lib.rs", &invalid)],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let journal_dir = root.join("target/journal");
                fs::create_dir_all(&journal_dir)?;
                let journal = Journal::create(&journal_dir, checkout.tree())?;
                let declarations = [QualifiedDeclaration {
                external_test: false,
                path: PathBuf::from("src/lib.rs"),
            }];

                let result = nominal_check(
                    &checkout,
                    &comparison,
                    &declarations,
                    &journal,
                    &serde_json::json!({}),
                );

                prop_assert!(
                    matches!(&result, Err(DriverError::InvalidUtf8 { path, source }) if path.as_os_str() == "src/lib.rs" && !source.to_string().is_empty()),
                    "expected InvalidUtf8, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_changed_nominal_binding_in_nominal_check(
                suffix in "[A-Z][a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, Journal, nominal_check};
            use crate::declaration::QualifiedDeclaration;

                let before = format!("pub struct Before{suffix};\n");
                let after = format!("pub struct After{suffix};\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let journal_dir = root.join("target/journal");
                fs::create_dir_all(&journal_dir)?;
                let journal = Journal::create(&journal_dir, checkout.tree())?;
                let declarations = [QualifiedDeclaration {
                external_test: false,
                path: PathBuf::from("src/lib.rs"),
            }];

                let result = nominal_check(
                    &checkout,
                    &comparison,
                    &declarations,
                    &journal,
                    &default_project(&root),
                );

                prop_assert!(matches!(&result, Err(DriverError::Selection(_))));
            }

            #[test]
            fn rejects_generated_unwritable_journal_in_nominal_check(
                suffix in "[A-Z][a-z]{1,6}",
            ) {
                use super::super::tests::run::{DEFAULT_MANIFEST, arrange_git_repo};
                use super::super::{Checkout, DriverError, Journal, nominal_check};
            use crate::declaration::QualifiedDeclaration;

                let before = "pub fn alpha() -> u8 { 1 }\n";
                let after = format!("{before}pub struct Added{suffix};\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let journal_dir = root.join("target/journal");
                fs::create_dir_all(&journal_dir)?;
                let journal = Journal::create(&journal_dir, checkout.tree())?;
                let events_path = journal_dir.join("events.jsonl");
                fs::remove_file(&events_path)?;
                fs::create_dir_all(&events_path)?;
                let declarations = [QualifiedDeclaration {
                external_test: false,
                path: PathBuf::from("src/lib.rs"),
            }];

                let result = nominal_check(
                    &checkout,
                    &comparison,
                    &declarations,
                    &journal,
                    &serde_json::json!({}),
                );

                prop_assert!(matches!(&result, Err(DriverError::Io(_))));
            }

            #[test]
            fn rejects_generated_inconsistent_scope_owner_in_scope_with(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope_with};

                let before = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let after = format!("pub fn {owner}() -> u8 {{ 2 }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope_with(
                    &root,
                    &comparison,
                    &default_project(&root),
                    &|file| comparison.working(file),
                    |_, _, function| {
                        Err(DriverError::InconsistentScope {
                            identity: function.identity.as_inner().to_owned(),
                        })
                    },
                );

                let matched = matches!(
                    &result,
                    Err(DriverError::InconsistentScope { identity }) if identity == &owner
                );
                prop_assert!(matched, "expected InconsistentScope for {owner}");
            }

            #[test]
            fn rejects_generated_conflicting_duplicate_function_in_add_owner(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{BTreeMap, DriverError, add_owner};
                use crate::selection::{changed_functions, source_targets_at};
                use crate::workspace::SourcePath;
                use std::path::Path;

                let before = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let after_a = format!("pub fn {owner}() -> u8 {{ 2 }}\n");
                let after_b = format!("pub fn {owner}() -> u8 {{ 22 }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after_a.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let project = default_project(&root);
                let targets = source_targets_at(&root, Path::new("src/lib.rs"), &project, &|path| {
                    Ok(fs::read(root.join(path)).ok())
                })
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let Some(target) = targets.first() else {
                    return Err(TestCaseError::fail("expected single target"));
                };
                let lib_path = SourcePath::try_new(String::from("src/lib.rs"))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let first_sel =
                    changed_functions(&lib_path, &[], &before, &after_a, &after_a)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let Some(first) = first_sel.functions.into_iter().next() else {
                    return Err(TestCaseError::fail("expected selected owner"));
                };
                let second_sel =
                    changed_functions(&lib_path, &[], &before, &after_b, &after_b)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let Some(conflicting) = second_sel.functions.into_iter().next() else {
                    return Err(TestCaseError::fail("expected conflicting owner"));
                };
                let mut owners = BTreeMap::new();
                add_owner(&mut owners, target, first)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = add_owner(&mut owners, target, conflicting);

                let matched = matches!(
                    &result,
                    Err(DriverError::InconsistentScope { identity }) if identity == &owner
                );
                prop_assert!(
                    matched,
                    "expected InconsistentScope from add_owner for {owner}, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_working_source_read_error_in_scope_with(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, CheckoutError, DriverError, add_owner, scope_with};
                use core::cell::Cell;
                use std::io;

                let before = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let after = format!("pub fn {owner}() -> u8 {{ 2 }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let calls = Cell::<u8>::new(0);

                let result = scope_with(
                    &root,
                    &comparison,
                    &default_project(&root),
                    &|file| {
                        let count = calls.get();
                        calls.set(count.wrapping_add(1));
                        if count == 2 {
                            return Err(CheckoutError::Io(io::Error::other("read failed")));
                        }
                        comparison.working(file)
                    },
                    add_owner,
                );

                prop_assert!(matches!(&result, Err(DriverError::Checkout(_))));
            }

            #[test]
            fn rejects_generated_missing_working_source_in_scope_with(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, add_owner, scope_with};
                use core::cell::Cell;

                let before = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let after = format!("pub fn {owner}() -> u8 {{ 2 }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let calls = Cell::<u8>::new(0);

                let result = scope_with(
                    &root,
                    &comparison,
                    &default_project(&root),
                    &|file| {
                        let count = calls.get();
                        calls.set(count.wrapping_add(1));
                        if count == 2 {
                            return Ok(None);
                        }
                        comparison.working(file)
                    },
                    add_owner,
                );

                let matched = matches!(
                    &result,
                    Err(DriverError::MissingWorkingSource { path }) if path.as_inner() == "src/lib.rs"
                );
                prop_assert!(matched, "expected MissingWorkingSource");
            }

            #[test]
            fn rejects_generated_non_utf8_working_source_in_scope_with(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, add_owner, scope_with};
                use core::cell::Cell;

                let before = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let after = format!("pub fn {owner}() -> u8 {{ 2 }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let calls = Cell::<u8>::new(0);

                let result = scope_with(
                    &root,
                    &comparison,
                    &default_project(&root),
                    &|file| {
                        let count = calls.get();
                        calls.set(count.wrapping_add(1));
                        if count == 2 {
                            return Ok(Some(vec![u8::MAX]));
                        }
                        comparison.working(file)
                    },
                    add_owner,
                );

                prop_assert!(matches!(&result, Err(DriverError::FromUtf8(_))));
            }

            #[test]
            fn loads_generated_owner_source_when_root_is_non_canonical(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};
                use crate::workspace::SourcePath;

                let before = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let after = format!("pub fn {owner}() -> u8 {{ 2 }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let non_canonical = root.join("src/..");

                let scoped = scope(&non_canonical, &comparison, &default_project(&root))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let lib_path = SourcePath::try_new(String::from("src/lib.rs"))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(
                    scoped.sources.get(&lib_path).map(String::as_str),
                    Some(after.as_str())
                );
            }

            #[test]
            fn skips_generated_external_test_file_in_nominal_check(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{DEFAULT_MANIFEST, arrange_git_repo};
                use super::super::{Checkout, Journal, nominal_check};
                use crate::declaration::QualifiedDeclaration;

                let lib = format!("pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests;\n");
                let before = format!(
                    "mod {owner} {{ #[test] fn ok() {{}} }}\nmod {orphan} {{ struct Fixture; #[test] fn stale() {{}} }}\n"
                );
                let after = format!("mod {owner} {{ #[test] fn ok() {{}} }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", lib.as_bytes()), ("src/tests.rs", before.as_bytes())],
                    &[("src/tests.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let journal_dir = root.join("target/journal");
                fs::create_dir_all(&journal_dir)?;
                let journal = Journal::create(&journal_dir, checkout.tree())?;
                let declarations = [QualifiedDeclaration {
                    external_test: true,
                    path: PathBuf::from("src/tests.rs"),
                }];

                let result = nominal_check(
                    &checkout,
                    &comparison,
                    &declarations,
                    &journal,
                    &serde_json::json!({}),
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert!(result.is_none());
            }

            #[test]
            fn tags_generated_external_and_production_declarations_separately(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};
                use crate::declaration::QualifiedDeclaration;

                let lib_before = format!("pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests;\n");
                let lib_after = format!(
                    "pub struct Added;\npub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests;\n"
                );
                let tests_before = format!("mod {owner} {{ #[test] fn ok() {{}} }}\n");
                let tests_after = format!("// comment\nmod {owner} {{ #[test] fn ok() {{}} }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[
                        ("src/lib.rs", lib_before.as_bytes()),
                        ("src/tests.rs", tests_before.as_bytes()),
                    ],
                    &[
                        ("src/lib.rs", lib_after.as_bytes()),
                        ("src/tests.rs", tests_after.as_bytes()),
                    ],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let scoped = scope(&root, &comparison, &default_project(&root))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let lib_decl = QualifiedDeclaration {
                    external_test: false,
                    path: PathBuf::from("src/lib.rs"),
                };
                let tests_decl = QualifiedDeclaration {
                    external_test: true,
                    path: PathBuf::from("src/tests.rs"),
                };
                prop_assert!(scoped.declarations.contains(&lib_decl));
                prop_assert!(scoped.declarations.contains(&tests_decl));
            }

            #[test]
            fn allows_deleting_generated_inline_orphan_while_owner_suite_remains(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};
                use crate::declaration::QualifiedDeclaration;

                let before = format!(
                    "pub fn {owner}() -> u8 {{ let line = 1; line }}\npub fn column() -> u8 {{ 1 }}\n#[cfg(test)] mod proptests {{ mod {owner} {{ #[test] fn prop() {{}} }} }}\n#[cfg(test)] mod tests {{ mod {owner} {{ #[test] fn ok() {{}} }} mod {orphan} {{ struct Fixture; #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!(
                    "pub fn {owner}() -> u8 {{ let line = 1; line }}\npub fn column() -> u8 {{ 1 }}\n#[cfg(test)] mod proptests {{ mod {owner} {{ #[test] fn prop() {{}} }} }}\n#[cfg(test)] mod tests {{ mod {owner} {{ #[test] fn ok() {{}} }} }}\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let scoped = scope(&root, &comparison, &default_project(&root))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert!(scoped.owners.is_empty());
                prop_assert_eq!(
                    scoped.declarations,
                    vec![QualifiedDeclaration {
                        external_test: false,
                        path: PathBuf::from("src/lib.rs"),
                    }]
                );
            }

            #[test]
            fn allows_deleting_generated_entire_inline_orphaned_test_module(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};
                use crate::declaration::QualifiedDeclaration;

                let before = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests {{ mod {orphan} {{ struct Fixture; #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let scoped = scope(&root, &comparison, &default_project(&root))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert!(scoped.owners.is_empty());
                prop_assert_eq!(
                    scoped.declarations,
                    vec![QualifiedDeclaration {
                        external_test: false,
                        path: PathBuf::from("src/lib.rs"),
                    }]
                );
            }

            #[test]
            fn allows_deleting_generated_sole_inline_orphan_leaving_empty_container(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};
                use crate::declaration::QualifiedDeclaration;

                let before = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!("pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests {{}}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let scoped = scope(&root, &comparison, &default_project(&root))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert!(scoped.owners.is_empty());
                prop_assert_eq!(
                    scoped.declarations,
                    vec![QualifiedDeclaration {
                        external_test: false,
                        path: PathBuf::from("src/lib.rs"),
                    }]
                );
            }

            #[test]
            fn allows_deleting_generated_nested_inline_orphan_container(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                child in "child_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};

                let before = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests {{ mod {owner} {{ #[test] fn ok() {{}} }} mod {orphan} {{ mod {child} {{ #[test] fn stale() {{}} }} }} }}\n"
                );
                let after = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests {{ mod {owner} {{ #[test] fn ok() {{}} }} }}\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let scoped = scope(&root, &comparison, &default_project(&root))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert!(scoped.owners.is_empty());
            }

            #[test]
            fn allows_deleting_generated_root_direct_orphan_without_public_owners(
                helper in "helper_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};

                let before = format!(
                    "fn {helper}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests {{ #[test] fn stale() {{}} }}\n"
                );
                let after = format!("fn {helper}() -> u8 {{ 1 }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let scoped = scope(&root, &comparison, &default_project(&root))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert!(scoped.owners.is_empty());
            }

            #[test]
            fn allows_deleting_generated_orphan_across_shebang_nested_and_verus_modules(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};

                let before = format!(
                    "#!/usr/bin/env rust\nmod ext;\nmod inner {{ pub fn {owner}() -> u8 {{ 1 }} #[cfg(test)] mod tests {{ mod {owner} {{ #[test] fn ok() {{}} }} mod {orphan} {{ #[test] fn stale() {{}} }} }} }}\n::vstd::prelude::verus! {{ pub fn verified() -> u8 {{ 2 }} #[cfg(test)] mod tests {{ mod verified {{ #[test] fn ok() {{}} }} mod {orphan} {{ #[test] fn stale() {{}} }} }} }}\n"
                );
                let after = format!(
                    "#!/usr/bin/env rust\nmod ext;\nmod inner {{ pub fn {owner}() -> u8 {{ 1 }} #[cfg(test)] mod tests {{ mod {owner} {{ #[test] fn ok() {{}} }} }} }}\n::vstd::prelude::verus! {{ pub fn verified() -> u8 {{ 2 }} #[cfg(test)] mod tests {{ mod verified {{ #[test] fn ok() {{}} }} }} }}\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[
                        ("src/lib.rs", before.as_bytes()),
                        ("src/ext.rs", b"pub fn ext_fn() {}\n"),
                    ],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let scoped = scope(&root, &comparison, &default_project(&root))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert!(scoped.owners.is_empty());
            }

            #[test]
            fn allows_deleting_generated_orphan_with_fixture_from_external_test_file(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, Journal, nominal_check, scope};
                use crate::declaration::QualifiedDeclaration;

                let inner = format!("pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests;\n");
                let before_tests = format!(
                    "mod {owner} {{ #[test] fn ok() {{}} }}\nmod {orphan} {{ struct Fixture; #[test] fn stale() {{}} }}\n"
                );
                let after_tests = format!("mod {owner} {{ #[test] fn ok() {{}} }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[
                        ("src/lib.rs", b"pub mod inner;\n"),
                        ("src/inner.rs", inner.as_bytes()),
                        ("src/inner/tests.rs", before_tests.as_bytes()),
                    ],
                    &[("src/inner/tests.rs", after_tests.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let project = default_project(&root);
                let journal_dir = root.join("target/journal");
                fs::create_dir_all(&journal_dir)?;
                let journal = Journal::create(&journal_dir, checkout.tree())?;

                let scoped = scope(&root, &comparison, &project)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let nominal = nominal_check(
                    &checkout,
                    &comparison,
                    &scoped.declarations,
                    &journal,
                    &project,
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert!(scoped.owners.is_empty());
                prop_assert_eq!(
                    scoped.declarations,
                    vec![QualifiedDeclaration {
                        external_test: true,
                        path: PathBuf::from("src/inner/tests.rs"),
                    }]
                );
                prop_assert!(nominal.is_none());
            }

            #[test]
            fn rejects_generated_emptying_direct_orphan_in_external_test_file(
                helper in "helper_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let lib = format!("fn {helper}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests;\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[
                        ("src/lib.rs", lib.as_bytes()),
                        ("src/tests.rs", b"#[test] fn stale() {}\n"),
                    ],
                    &[("src/tests.rs", b"")],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Selection(error))
                        if error.to_string().contains("has no public owner")
                );
                prop_assert!(rejected, "expected retained external orphan rejection");
            }

            #[test]
            fn rejects_generated_orphan_deletion_above_line_macro_const(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let before = format!(
                    "#[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\npub const LIMIT: u32 = line!();\npub fn {owner}() -> u32 {{ LIMIT }}\n"
                );
                let after = format!("pub const LIMIT: u32 = line!();\npub fn {owner}() -> u32 {{ LIMIT }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Foundation(error))
                        if error.to_string().contains("mod tests")
                );
                prop_assert!(rejected, "expected line!() guard rejection");
            }

            #[test]
            fn rejects_generated_orphan_deletion_with_column_macro_const(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let before = format!(
                    "#[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\npub const COL: u32 = {{ column!() }};\npub fn {owner}() -> u32 {{ COL }}\n"
                );
                let after = format!("pub const COL: u32 = {{ column!() }};\npub fn {owner}() -> u32 {{ COL }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Foundation(error))
                        if error.to_string().contains("mod tests")
                );
                prop_assert!(rejected, "expected column!() guard rejection");
            }

            #[test]
            fn rejects_generated_const_reorder_alongside_orphan_deletion(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let before = format!(
                    "pub const LIMIT: u32 = 1;\npub fn {owner}() -> u32 {{ LIMIT }}\n#[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after =
                    format!("pub fn {owner}() -> u32 {{ LIMIT }}\npub const LIMIT: u32 = 1;\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Foundation(error))
                        if error.to_string().contains("reordered declarations")
                );
                prop_assert!(rejected, "expected reorder rejection");
            }

            #[test]
            fn rejects_generated_surviving_inline_suite_reorder_alongside_orphan_deletion(
                first in "first_[a-z]{1,6}",
                second in "second_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let before = format!(
                    "pub fn {first}() -> u8 {{ 1 }}\npub fn {second}() -> u8 {{ 2 }}\n#[cfg(test)] mod tests {{ mod {first} {{ #[test] fn a() {{}} }} mod {second} {{ #[test] fn b() {{}} }} mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!(
                    "pub fn {first}() -> u8 {{ 1 }}\npub fn {second}() -> u8 {{ 2 }}\n#[cfg(test)] mod tests {{ mod {second} {{ #[test] fn b() {{}} }} mod {first} {{ #[test] fn a() {{}} }} }}\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Foundation(error))
                        if error.to_string().contains("mod tests")
                );
                prop_assert!(rejected, "expected surviving inline suite reorder rejection");
            }

            #[test]
            fn rejects_generated_surviving_external_suite_reorder_alongside_orphan_deletion(
                first in "first_[a-z]{1,6}",
                second in "second_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let lib = format!(
                    "pub fn {first}() -> u8 {{ 1 }}\npub fn {second}() -> u8 {{ 2 }}\n#[cfg(test)] mod tests;\n"
                );
                let before_tests = format!(
                    "mod {first} {{ #[test] fn a() {{}} }}\nmod {second} {{ #[test] fn b() {{}} }}\nmod {orphan} {{ #[test] fn stale() {{}} }}\n"
                );
                let after_tests = format!(
                    "mod {second} {{ #[test] fn b() {{}} }}\nmod {first} {{ #[test] fn a() {{}} }}\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[
                        ("src/lib.rs", lib.as_bytes()),
                        ("src/tests.rs", before_tests.as_bytes()),
                    ],
                    &[("src/tests.rs", after_tests.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Foundation(error))
                        if error.to_string().contains("reordered declarations")
                );
                prop_assert!(rejected, "expected surviving external suite reorder rejection");
            }

            #[test]
            fn rejects_generated_cfg_test_excluded_module_edit_alongside_orphan_deletion(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let before = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod plat {{ #[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn real() {{}} }} }} }}\n#[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod plat {{ #[cfg(test)] mod tests {{}} }}\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Foundation(error))
                        if error.to_string().contains("mod plat")
                );
                prop_assert!(rejected, "expected excluded cfg(test) module rejection");
            }

            #[test]
            fn rejects_generated_inactive_feature_module_edit_alongside_orphan_deletion(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let before = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(not(feature = \"extra\"))] mod off {{ #[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn keep() {{}} }} }} }}\n#[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(not(feature = \"extra\"))] mod off {{ #[cfg(test)] mod tests {{}} }}\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Foundation(error))
                        if error.to_string().contains("mod off")
                );
                prop_assert!(rejected, "expected inactive-feature module rejection");
            }

            #[test]
            fn rejects_generated_non_verus_macro_edit_alongside_orphan_deletion(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let before = format!(
                    "macro_rules! opaque_macro {{ ($($tt:tt)*) => {{}}; }}\npub fn {owner}() -> u8 {{ 1 }}\nopaque_macro! {{ #[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn hidden() {{}} }} }} }}\n#[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!(
                    "macro_rules! opaque_macro {{ ($($tt:tt)*) => {{}}; }}\npub fn {owner}() -> u8 {{ 1 }}\nopaque_macro! {{}}\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Foundation(error))
                        if error.to_string().contains("opaque_macro")
                );
                prop_assert!(rejected, "expected non-Verus macro edit rejection");
            }

            #[test]
            fn rejects_generated_inline_test_module_reorder_without_orphan_deletion(
                first in "first_[a-z]{1,6}",
                second in "second_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let before = format!(
                    "pub fn {first}() -> u8 {{ 1 }}\npub fn {second}() -> u8 {{ 2 }}\n#[cfg(test)] mod tests {{ mod {first} {{ #[test] fn a() {{}} }} mod {second} {{ #[test] fn b() {{}} }} }}\n"
                );
                let after = format!(
                    "pub fn {first}() -> u8 {{ 1 }}\npub fn {second}() -> u8 {{ 2 }}\n#[cfg(test)] mod tests {{ mod {second} {{ #[test] fn b() {{}} }} mod {first} {{ #[test] fn a() {{}} }} }}\n"
                );
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Foundation(error))
                        if error.to_string().contains("mod tests")
                );
                prop_assert!(rejected, "expected non-orphan reorder rejection");
            }

            #[test]
            fn rejects_generated_declaration_edit_alongside_orphan_deletion(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                value in 1..u8::MAX,
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, DriverError, scope};

                let next = value.wrapping_add(1);
                let before = format!(
                    "const LIMIT: u8 = {value};\npub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!("const LIMIT: u8 = {next};\npub fn {owner}() -> u8 {{ 1 }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", before.as_bytes())],
                    &[("src/lib.rs", after.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let result = scope(&root, &comparison, &default_project(&root));

                let rejected = matches!(
                    &result,
                    Err(DriverError::Foundation(error))
                        if error.to_string().contains("const LIMIT")
                            && !error.to_string().contains("mod tests")
                );
                prop_assert!(rejected, "expected declaration rejection");
            }

            #[test]
            fn selects_generated_owner_when_external_test_file_adds_direct_item(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{Checkout, scope};

                let lib = format!("pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests;\n");
                let before_tests = format!(
                    "mod {owner} {{ #[test] fn ok() {{}} }}\nmod {orphan} {{ #[test] fn stale() {{}} }}\n"
                );
                let after_tests =
                    format!("const EXTRA: u8 = 1;\nmod {owner} {{ #[test] fn ok() {{}} }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[
                        ("src/lib.rs", lib.as_bytes()),
                        ("src/tests.rs", before_tests.as_bytes()),
                    ],
                    &[("src/tests.rs", after_tests.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let checkout = Checkout::capture(&root, &root.join("target"), &[])
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let comparison = checkout
                    .comparison(None)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                let scoped = scope(&root, &comparison, &default_project(&root))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert_eq!(scoped.owners.len(), 1);
                prop_assert!(
                    scoped
                        .owners
                        .first()
                        .is_some_and(|row| row.function.identity.as_inner().as_str() == owner)
                );
            }

            #[test]
            fn returns_none_from_generated_strip_on_unparseable_before(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::alloc::collections::BTreeSet;
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{SuiteKey, strip_admitted_orphans};
                use crate::selection::source_targets_at;
                use std::path::Path;

                let valid = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let invalid = format!("pub fn {owner}( {{");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", valid.as_bytes())],
                    &[],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let targets = source_targets_at(
                    &root,
                    Path::new("src/lib.rs"),
                    &default_project(&root),
                    &|path| Ok(fs::read(root.join(path)).ok()),
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let Some(target) = targets.first() else {
                    return Err(TestCaseError::fail("expected single target"));
                };
                let deleted = BTreeSet::from([SuiteKey::new(
                    Vec::new(),
                    "tests".to_owned(),
                    vec!["orphan".to_owned()],
                )]);

                prop_assert!(strip_admitted_orphans(&invalid, &valid, target, &deleted).is_none());
            }

            #[test]
            fn returns_none_from_generated_strip_on_unparseable_after(
                owner in "owner_[a-z]{1,6}",
            ) {
                use super::super::alloc::collections::BTreeSet;
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{SuiteKey, strip_admitted_orphans};
                use crate::selection::source_targets_at;
                use std::path::Path;

                let valid = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let invalid = format!("pub fn {owner}( {{");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", valid.as_bytes())],
                    &[],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let targets = source_targets_at(
                    &root,
                    Path::new("src/lib.rs"),
                    &default_project(&root),
                    &|path| Ok(fs::read(root.join(path)).ok()),
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let Some(target) = targets.first() else {
                    return Err(TestCaseError::fail("expected single target"));
                };
                let deleted = BTreeSet::from([SuiteKey::new(
                    Vec::new(),
                    "tests".to_owned(),
                    vec!["orphan".to_owned()],
                )]);

                prop_assert!(strip_admitted_orphans(&valid, &invalid, target, &deleted).is_none());
            }

            #[test]
            fn returns_none_from_generated_strip_on_external_test_support(
                helper in "helper_[a-z]{1,6}",
            ) {
                use super::super::alloc::collections::BTreeSet;
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{SuiteKey, strip_admitted_orphans};
                use crate::selection::source_targets_at;
                use std::path::Path;

                let support = format!("pub fn {helper}() {{}}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[
                        ("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod test_support;\n"),
                        ("src/test_support.rs", support.as_bytes()),
                    ],
                    &[],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let targets = source_targets_at(
                    &root,
                    Path::new("src/test_support.rs"),
                    &default_project(&root),
                    &|path| Ok(fs::read(root.join(path)).ok()),
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let Some(target) = targets.first() else {
                    return Err(TestCaseError::fail("expected single test_support target"));
                };
                let deleted = BTreeSet::from([SuiteKey::new(
                    Vec::new(),
                    "tests".to_owned(),
                    vec!["orphan".to_owned()],
                )]);

                prop_assert!(strip_admitted_orphans(&support, &support, target, &deleted).is_none());
            }

            #[test]
            fn preserves_generated_malformed_verus_and_partial_nested_parent_during_strip(
                keep in "keep_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::alloc::collections::BTreeSet;
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{SuiteKey, strip_admitted_orphans};
                use crate::selection::source_targets_at;
                use std::path::Path;

                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[("src/lib.rs", b"pub fn alpha() -> u8 { 1 }\n")],
                    &[],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let targets = source_targets_at(
                    &root,
                    Path::new("src/lib.rs"),
                    &default_project(&root),
                    &|path| Ok(fs::read(root.join(path)).ok()),
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let Some(target) = targets.first() else {
                    return Err(TestCaseError::fail("expected single target"));
                };
                let deleted = BTreeSet::from([SuiteKey::new(
                    Vec::new(),
                    "tests".to_owned(),
                    vec!["parent".to_owned(), orphan.clone()],
                )]);
                let before = format!(
                    "#[cfg(test)] mod proptests;\n::vstd::prelude::verus! {{ fn broken() => }}\n#[cfg(test)] mod tests {{ mod ext; mod parent {{ mod {keep} {{}} mod {orphan} {{ #[test] fn stale() {{}} }} }} }}\n"
                );
                let after = format!(
                    "#[cfg(test)] mod proptests;\n::vstd::prelude::verus! {{ fn broken() => }}\n#[cfg(test)] mod tests {{ mod ext; mod parent {{ mod {keep} {{}} }} }}\n"
                );

                let stripped = strip_admitted_orphans(&before, &after, target, &deleted);

                let preserved = stripped.as_deref().is_some_and(|out| {
                    out.contains("broken")
                        && out.contains("mod ext")
                        && out.contains(&keep)
                        && !out.contains(&orphan)
                });
                prop_assert!(preserved, "unexpected stripped output");
            }

            #[test]
            fn detects_generated_raw_line_and_column_macros(
                const_name in "POS_[A-Z]{1,6}",
                macro_name in prop_oneof![Just("r#line"), Just("r#column")],
            ) {
                use super::super::contains_line_or_column_macro;
                use crate::parser::parse_file;
                use quote::ToTokens as _;

                let source = format!("pub const {const_name}: u32 = core::{macro_name}!();\n");
                let file =
                    parse_file(&source).map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert!(contains_line_or_column_macro(file.to_token_stream()));
            }

            #[test]
            fn admits_generated_line_and_column_inequality_comparisons(
                value in u16::MIN..u16::MAX,
            ) {
                use super::super::contains_line_or_column_macro;
                use crate::parser::parse_file;
                use quote::ToTokens as _;

                let source = format!(
                    "pub fn check(line: u32, column: u32) -> bool {{ line != {value} && column != {value} }}\n"
                );
                let file =
                    parse_file(&source).map_err(|err| TestCaseError::fail(err.to_string()))?;

                prop_assert!(!contains_line_or_column_macro(file.to_token_stream()));
            }

            #[test]
            fn strips_generated_external_orphan_under_production_tests_module(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
            ) {
                use super::super::alloc::collections::BTreeSet;
                use super::super::tests::run::{
                    DEFAULT_MANIFEST, arrange_git_repo, default_project,
                };
                use super::super::{SuiteKey, strip_admitted_orphans};
                use crate::selection::source_targets_at;
                use std::path::Path;

                let prod_tests = format!(
                    "pub mod sub {{ pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod tests;\n}}\n"
                );
                let before_tests = format!(
                    "mod {owner} {{ #[test] fn ok() {{}} }}\nmod {orphan} {{ #[test] fn stale() {{}} }}\n"
                );
                let after_tests = format!("mod {owner} {{ #[test] fn ok() {{}} }}\n");
                let (_temp, root) = arrange_git_repo(
                    DEFAULT_MANIFEST,
                    &[
                        ("src/lib.rs", b"pub mod tests;\n"),
                        ("src/tests.rs", prod_tests.as_bytes()),
                        ("src/tests/sub/tests.rs", before_tests.as_bytes()),
                    ],
                    &[("src/tests/sub/tests.rs", after_tests.as_bytes())],
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let targets = source_targets_at(
                    &root,
                    Path::new("src/tests/sub/tests.rs"),
                    &default_project(&root),
                    &|path| Ok(fs::read(root.join(path)).ok()),
                )
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let Some(target) = targets.first() else {
                    return Err(TestCaseError::fail(
                        "expected external test target under production tests module",
                    ));
                };
                let deleted = BTreeSet::from([SuiteKey::new(
                    vec!["tests".to_owned(), "sub".to_owned()],
                    "tests".to_owned(),
                    vec![orphan.clone()],
                )]);

                let stripped = strip_admitted_orphans(&before_tests, &after_tests, target, &deleted);

                let ok = stripped
                    .as_deref()
                    .is_some_and(|out| out.contains(&owner) && !out.contains(&orphan));
                prop_assert!(ok, "expected orphan stripped under production tests module");
            }
        }
    }

    mod attribution_failure {
        mod fmt {
            mod display {
                mod fmt {
                    #![expect(
                        clippy::expect_used,
                        reason = "generated non-empty ASCII strings are valid mutant identifiers"
                    )]
                    use crate::driver::{AttributionFailure, fmt_attribution_failures};
                    use crate::mutation::MutantId;
                    use proptest::prelude::*;
                    use proptest::test_runner::FileFailurePersistence;

                    proptest! {
                        #![proptest_config(ProptestConfig { cases: 16, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                        #[test]
                        fn embeds_every_mutant_id_in_rendered_diagnostic(
                            first_raw in "[a-z][a-z0-9-]{0,10}",
                            second_raw in "[a-z][a-z0-9-]{0,10}",
                        ) {
                            let first = MutantId::try_new(first_raw.clone()).expect("valid id");
                            let second = MutantId::try_new(second_raw.clone()).expect("valid id");
                            let dup = AttributionFailure::Duplicate(first.clone());
                            let missing =
                                AttributionFailure::Missing(vec![first.clone(), second.clone()]);
                            let contradicted =
                                AttributionFailure::PolicyContradictedByTest(first.clone());
                            let lint_missing = AttributionFailure::PolicyLintMissing(vec![
                                first.clone(),
                                second.clone(),
                            ]);
                            let rejected = AttributionFailure::PolicyRejectedBeforeTests(first);
                            let unexpected = AttributionFailure::Unexpected(second);

                            prop_assert_eq!(
                                dup.to_string(),
                                format!("duplicate mutation result {first_raw}")
                            );
                            prop_assert_eq!(
                                missing.to_string(),
                                format!("missing mutation results for [{first_raw}, {second_raw}]")
                            );
                            prop_assert_eq!(
                                contradicted.to_string(),
                                format!(
                                    "new equivalence policy for {first_raw} is contradicted by a test failure"
                                )
                            );
                            prop_assert_eq!(
                                lint_missing.to_string(),
                                format!(
                                    "new equivalence policy for {first_raw}, {second_raw} did not produce its named lint"
                                )
                            );
                            prop_assert_eq!(
                                rejected.to_string(),
                                format!(
                                    "new equivalence policy for {first_raw} cannot be verified because the mutant was rejected before tests"
                                )
                            );
                            prop_assert_eq!(
                                unexpected.to_string(),
                                format!("unexpected mutation result {second_raw}")
                            );
                            let joined = fmt_attribution_failures(&[dup, unexpected]);
                            prop_assert_eq!(
                                joined,
                                format!(
                                    "duplicate mutation result {first_raw}; unexpected mutation result {second_raw}"
                                )
                            );
                        }
                    }
                }
            }
        }
    }

    mod owner_key {
        mod ord {
            mod cmp {
                #![expect(
                    clippy::expect_used,
                    reason = "generated identifiers satisfy PackageName, TargetName, SourcePath, and FunctionIdentity bounds"
                )]
                use super::super::super::super::OwnerKey;
                use crate::selection::FunctionIdentity;
                use crate::workspace::{
                    PackageName, SourcePath, TargetKey, TargetKind, TargetName,
                };
                use core::cmp::Ordering;
                use proptest::prelude::*;
                use proptest::test_runner::FileFailurePersistence;

                proptest! {
                    #![proptest_config(ProptestConfig { cases: 32, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/driver.txt"))), ..ProptestConfig::default() })]
                    #[test]
                    fn orders_by_target_then_component_path_then_identity(
                        pkg_a in "a_[a-z]{1,4}",
                        pkg_b in "b_[a-z]{1,4}",
                        stem in "[a-z]{1,5}",
                        child in "[a-z]{1,5}",
                        id_low in "a_[a-z]{1,5}",
                        id_high in "z_[a-z]{1,5}",
                    ) {
                        let target_a = TargetKey::new(
                            PackageName::try_new(pkg_a.clone()).expect("pkg_a"),
                            TargetKind::Lib,
                            TargetName::try_new(pkg_a).expect("tgt_a"),
                        );
                        let target_b = TargetKey::new(
                            PackageName::try_new(pkg_b.clone()).expect("pkg_b"),
                            TargetKind::Lib,
                            TargetName::try_new(pkg_b).expect("tgt_b"),
                        );
                        let nested_path = SourcePath::try_new(format!("src/{stem}/{child}.rs"))
                            .expect("nested path");
                        let sibling_path =
                            SourcePath::try_new(format!("src/{stem}.rs")).expect("sibling path");
                        let low_id = FunctionIdentity::try_new(id_low).expect("low id");
                        let high_id = FunctionIdentity::try_new(id_high).expect("high id");

                        let target_first = OwnerKey {
                            target: target_a.clone(),
                            file: sibling_path.clone(),
                            identity: high_id.clone(),
                        };
                        let target_second = OwnerKey {
                            target: target_b,
                            file: nested_path.clone(),
                            identity: low_id.clone(),
                        };
                        prop_assert_eq!(target_first.cmp(&target_second), Ordering::Less);

                        let nested = OwnerKey {
                            target: target_a.clone(),
                            file: nested_path,
                            identity: high_id.clone(),
                        };
                        let sibling = OwnerKey {
                            target: target_a.clone(),
                            file: sibling_path.clone(),
                            identity: low_id.clone(),
                        };
                        prop_assert_eq!(nested.cmp(&sibling), Ordering::Less);

                        let tie_low = OwnerKey {
                            target: target_a.clone(),
                            file: sibling_path.clone(),
                            identity: low_id,
                        };
                        let tie_high = OwnerKey {
                            target: target_a,
                            file: sibling_path,
                            identity: high_id,
                        };
                        prop_assert_eq!(tie_low.cmp(&tie_high), Ordering::Less);
                    }
                }
            }
        }

        mod partial_ord {
            mod partial_cmp {
                #![expect(
                    clippy::expect_used,
                    reason = "generated identifiers satisfy PackageName, TargetName, SourcePath, and FunctionIdentity bounds"
                )]
                use super::super::super::super::OwnerKey;
                use crate::selection::FunctionIdentity;
                use crate::workspace::{
                    PackageName, SourcePath, TargetKey, TargetKind, TargetName,
                };
                use proptest::prelude::*;
                use proptest::test_runner::FileFailurePersistence;

                proptest! {
                    #![proptest_config(ProptestConfig { cases: 32, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/driver.txt"))), ..ProptestConfig::default() })]
                    #[test]
                    fn always_matches_some_total_cmp(
                        pkg_a in "[a-z]{2,5}",
                        pkg_b in "[a-z]{2,5}",
                        path_a in prop_oneof![
                            Just(String::from("src/foo/bar.rs")),
                            Just(String::from("src/foo.rs")),
                            Just(String::from("src/lib.rs")),
                        ],
                        path_b in prop_oneof![
                            Just(String::from("src/foo/bar.rs")),
                            Just(String::from("src/foo.rs")),
                            Just(String::from("src/lib.rs")),
                        ],
                        id_a in "[a-z]{2,5}",
                        id_b in "[a-z]{2,5}",
                    ) {
                        let left = OwnerKey {
                            target: TargetKey::new(
                                PackageName::try_new(pkg_a.clone()).expect("pkg_a"),
                                TargetKind::Lib,
                                TargetName::try_new(pkg_a).expect("tgt_a"),
                            ),
                            file: SourcePath::try_new(path_a).expect("path_a"),
                            identity: FunctionIdentity::try_new(id_a).expect("id_a"),
                        };
                        let right = OwnerKey {
                            target: TargetKey::new(
                                PackageName::try_new(pkg_b.clone()).expect("pkg_b"),
                                TargetKind::Lib,
                                TargetName::try_new(pkg_b).expect("tgt_b"),
                            ),
                            file: SourcePath::try_new(path_b).expect("path_b"),
                            identity: FunctionIdentity::try_new(id_b).expect("id_b"),
                        };

                        prop_assert_eq!(left.partial_cmp(&right), Some(left.cmp(&right)));
                    }
                }
            }
        }
    }
}
