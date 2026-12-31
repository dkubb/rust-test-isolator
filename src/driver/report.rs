//! Typed run-report primitives and models produced by foreground verification.

extern crate alloc;

use super::Request;
use crate::Status;
use crate::checkout::GitTreeId;
use crate::coverage::{CoverageRow, TestsReport};
use crate::events::is_valid_mutant_witness;
use crate::mutation::MutantId;
use crate::selection::{FunctionIdentity, TestPrefix};
use crate::workspace::{NonProductionReason, PackageName, SourcePath, TargetName};
use crate::{CheckEvidence, NonBlankText, PropertyOutcome, UnitOutcome};
use alloc::collections::BTreeSet;
use core::fmt::{self, Display};
use core::mem;
use core::num::NonZeroUsize;
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Closed classification explaining why diff scoping skipped a non-production file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipReason {
    /// Non-Rust auxiliary file outside strict Cargo/toolchain configuration.
    AuxiliaryNonRustFile,
    /// Non-production, ineligible, or non-workspace Rust source file.
    NonProduction(NonProductionReason),
    /// Standalone `Cargo.toml` outside the active workspace member set.
    NonWorkspaceCargoManifest,
}

impl SkipReason {
    /// Stable human-readable label emitted in JSON and journal `skipped` entries.
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuxiliaryNonRustFile => "auxiliary non-Rust file",
            Self::NonProduction(reason) => reason.as_str(),
            Self::NonWorkspaceCargoManifest => "non-workspace Cargo manifest",
        }
    }
}

impl Display for SkipReason {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for SkipReason {
    #[inline]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// A changed path outside testable workspace production targets that diff scoping skipped cleanly.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SkippedFile {
    /// Workspace-relative path of the skipped change.
    pub path: PathBuf,
    /// Classification explaining why RTI skipped this file.
    pub reason: SkipReason,
}

/// 1-based line and character column computed from a UTF-8 byte offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceLocation {
    /// 1-based character column within `line`.
    pub column: NonZeroUsize,
    /// 1-based line number within the source file.
    pub line: NonZeroUsize,
}

/// One explicit function selector preserved verbatim in a [`ScopeRequest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ScopeFunctionRequest {
    /// Caller-supplied workspace-relative file path spelling.
    pub file: String,
    /// Caller-supplied qualified function identity spelling.
    pub function: String,
}

/// Explicit non-diff scope selector recorded in a run report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind")]
pub enum ScopeRequest {
    /// Every production function across workspace library and binary targets (`--all-functions`).
    #[serde(rename = "all-functions")]
    AllFunctions,
    /// One explicit `--function FILE QUALIFIED_NAME` selector.
    #[serde(rename = "function")]
    Function {
        /// Caller-supplied workspace-relative file path spelling.
        file: String,
        /// Caller-supplied qualified function identity spelling.
        function: String,
    },
    /// Explicit `--function` selectors (two or more in canonical order when constructed via [`Self::from_request`]).
    #[serde(rename = "functions")]
    Functions {
        /// Ordered selector list.
        functions: Vec<ScopeFunctionRequest>,
    },
}

impl ScopeRequest {
    /// Project a driver [`Request`] to its explicit report metadata, returning `None` for Git diffs.
    #[inline]
    #[must_use]
    pub fn from_request(request: &Request<'_>) -> Option<Self> {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow Request::Functions cleanly without ref patterns"
        )]
        match request {
            Request::AllFunctions => Some(Self::AllFunctions),
            Request::Diff(_) => None,
            Request::Functions(selectors) => Some(selectors.as_single().map_or_else(
                || {
                    Self::Functions {
                        functions: selectors
                            .iter()
                            .map(|selector| ScopeFunctionRequest {
                                file: selector.file().to_owned(),
                                function: selector.identity().to_owned(),
                            })
                            .collect(),
                    }
                },
                |only| Self::Function {
                    file: only.file().to_owned(),
                    function: only.identity().to_owned(),
                },
            )),
        }
    }
}

/// Corroborated mutation observation recorded in a run report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MutantReport {
    /// Verifier diagnostic, suite witness, or lint evidence payload.
    pub detail: Value,
    /// Typed oracle evidence from which closure, outcome, and suite labels derive.
    pub evidence: CheckEvidence,
    /// Workspace-relative source file mutated.
    pub file: SourcePath,
    /// Source-level qualified function identity owning the mutation.
    pub function: FunctionIdentity,
    /// Runner-assigned mutation identifier.
    pub id: MutantId,
    /// 1-based line and column of the mutation span when decoded from working source.
    pub location: Option<SourceLocation>,
    /// Original UTF-8 source fragment replaced by this mutation.
    pub original: String,
    /// Replacement UTF-8 source fragment applied by this mutation.
    pub replacement: String,
}

impl MutantReport {
    /// Whether this mutation's evidence closes the mutant.
    #[inline]
    #[must_use]
    pub const fn closed(&self) -> bool {
        self.evidence.closed()
    }

    /// Public outcome label projected from this mutation's typed evidence.
    #[inline]
    #[must_use]
    pub const fn outcome(&self) -> &'static str {
        self.evidence.report_labels().0
    }
}

impl Serialize for MutantReport {
    #[inline]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'row> {
            id: &'row MutantId,
            file: &'row SourcePath,
            #[serde(skip_serializing_if = "Option::is_none")]
            line: Option<usize>,
            #[serde(skip_serializing_if = "Option::is_none")]
            column: Option<usize>,
            function: &'row FunctionIdentity,
            original: &'row str,
            replacement: &'row str,
            outcome: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            unit: Option<UnitOutcome>,
            #[serde(skip_serializing_if = "Option::is_none")]
            property: Option<PropertyOutcome>,
            closed: bool,
            evidence: CheckEvidence,
            detail: &'row Value,
        }

        let (outcome, suites) = self.evidence.report_labels();
        Wire {
            id: &self.id,
            file: &self.file,
            line: self.location.map(|loc| loc.line.get()),
            column: self.location.map(|loc| loc.column.get()),
            function: &self.function,
            original: &self.original,
            replacement: &self.replacement,
            outcome,
            unit: suites.map(|(unit, _)| unit),
            property: suites.map(|(_, property)| property),
            closed: self.evidence.closed(),
            evidence: self.evidence,
            detail: &self.detail,
        }
        .serialize(serializer)
    }
}

/// Closed reason explaining why a selected function yielded zero viable mutation sites.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ZeroMutantReason {
    /// Mutation discovery generated no viable candidate inside the function span.
    #[verin(wire = "no viable mutation sites")]
    NoViableMutationSites,
}

/// Selected production function whose span yielded zero viable mutation sites.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ZeroMutantFunction {
    /// Workspace-relative source file.
    pub file: SourcePath,
    /// Source-level qualified function identity.
    pub function: FunctionIdentity,
    /// Closed reason why no viable mutation sites were generated.
    pub reason: ZeroMutantReason,
}

impl ZeroMutantFunction {
    /// Record a selected function that yielded no viable mutation sites.
    #[inline]
    #[must_use]
    pub const fn no_viable_sites(file: SourcePath, function: FunctionIdentity) -> Self {
        Self {
            file,
            function,
            reason: ZeroMutantReason::NoViableMutationSites,
        }
    }
}

/// Selected production function and its attributable test suites recorded in a run report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ScopeEntry {
    /// Workspace-relative source file.
    pub file: SourcePath,
    /// Source-level qualified function identity.
    pub function: FunctionIdentity,
    /// Local function or method identifier.
    pub name: String,
    /// Owning Cargo package name.
    pub package: PackageName,
    /// Attributable property test prefixes.
    pub property_prefixes: Vec<TestPrefix>,
    /// Owning Cargo target name.
    pub target: TargetName,
    /// Attributable unit test prefixes.
    pub unit_prefixes: Vec<TestPrefix>,
}

vstd::prelude::verus! {
    /// Closed summary of verification or fast-test evidence used to derive a completed status.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum CompletedEvidenceKind {
        /// No evidence rows, checks, skipped files, or test results were recorded.
        Empty,
        /// Verification evidence is non-empty and every recorded coverage row and mutant closed.
        AllClosed,
        /// Verification evidence contains at least one uncovered row or surviving/open mutant.
        HasOpen,
        /// Fast-test summary failed or lacked required test suites.
        FailedTests,
        /// Fast-test summary passed with positive unit and property test counts.
        PassedTests,
        /// Fast-test summary claimed to pass with zero unit or zero property tests.
        PassedTestsMissingCounts,
    }

    /// Verus-verified classification of a completed run outcome.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum CompletedClassification {
        /// Completed run passed all recorded checks.
        Passed,
        /// Completed run had at least one uncovered row or surviving/open mutant.
        Survived,
        /// Completed fast-test run had failures or missing suites.
        Failed,
        /// Completed run carried no evidence.
        EmptyEvidence,
        /// Passing fast-test summary omitted positive unit or property test counts.
        PassingTestsMissingCounts,
    }

    impl CompletedEvidenceKind {
        /// Summarize verification evidence flags into a closed evidence kind.
        const fn from_verification(has_any: bool, has_open: bool) -> (kind: Self)
            ensures
                has_open ==> kind == Self::HasOpen,
                (!has_open && has_any) ==> kind == Self::AllClosed,
                (!has_open && !has_any) ==> kind == Self::Empty,
        {
            if has_open {
                Self::HasOpen
            } else if has_any {
                Self::AllClosed
            } else {
                Self::Empty
            }
        }

        /// Summarize fast-test evidence flags into a closed evidence kind.
        const fn from_fast_tests(passed: bool, has_positive_counts: bool) -> (kind: Self)
            ensures
                !passed ==> kind == Self::FailedTests,
                (passed && has_positive_counts) ==> kind == Self::PassedTests,
                (passed && !has_positive_counts) ==> kind == Self::PassedTestsMissingCounts,
        {
            if !passed {
                Self::FailedTests
            } else if has_positive_counts {
                Self::PassedTests
            } else {
                Self::PassedTestsMissingCounts
            }
        }

        /// Derive the unique completed classification from this evidence summary.
        const fn classify(self) -> (classification: CompletedClassification)
            ensures
                (classification is Passed) <==> (self is AllClosed || self is PassedTests),
                (classification is Survived) <==> (self is HasOpen),
                (classification is Failed) <==> (self is FailedTests),
                (classification is EmptyEvidence) <==> (self is Empty),
                (classification is PassingTestsMissingCounts) <==> (self is PassedTestsMissingCounts),
        {
            match self {
                Self::Empty => CompletedClassification::EmptyEvidence,
                Self::AllClosed | Self::PassedTests => CompletedClassification::Passed,
                Self::HasOpen => CompletedClassification::Survived,
                Self::FailedTests => CompletedClassification::Failed,
                Self::PassedTestsMissingCounts => {
                    CompletedClassification::PassingTestsMissingCounts
                }
            }
        }
    }
}

/// Error constructing a [`RunOutcome`] from contradictory or empty evidence.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RunOutcomeError {
    /// A mutant or zero-mutant record carried a whitespace-only source file path.
    #[error("run evidence requires a nonblank source file path")]
    BlankFilePath,
    /// A skipped-file record carried an empty or whitespace-only path.
    #[error("skipped file record requires a nonblank path")]
    BlankSkippedPath,
    /// A fast-test summary contained an empty or whitespace-only `missing` entry.
    #[error("fast-test missing suite entries must be nonblank")]
    BlankTestsMissingEntry,
    /// Two mutant reports carried the same mutant identifier.
    #[error("duplicate mutant id `{id}` in run evidence")]
    DuplicateMutantId {
        /// Duplicated mutant identifier.
        id: MutantId,
    },
    /// Completed run carried no coverage rows, mutants, zero-mutant records, foundation checks, or skipped files.
    #[error("completed run report requires at least one evidence item")]
    EmptyCompletedEvidence,
    /// A mutant report carried a missing, blank, or malformed witness payload.
    #[error("mutant `{id}` requires a non-empty witness payload")]
    InvalidMutantWitness {
        /// Mutant identifier whose witness payload failed validation.
        id: MutantId,
    },
    /// A function appeared in both mutant reports and zero-mutant records.
    #[error(
        "function `{function}` in `{file}` cannot appear in both mutants and zero_mutant_functions"
    )]
    OverlappingMutantAndZeroMutantFunction {
        /// Workspace-relative source path carrying both records.
        file: SourcePath,
        /// Qualified function identity carrying both records.
        function: FunctionIdentity,
    },
    /// Passing fast-test summary reported zero unit tests or zero property tests.
    #[error("passing fast-test report requires positive unit and property test counts")]
    PassingTestsMissingSuiteCounts,
}

/// Isolated coverage and mutation evidence collected during verification modes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VerificationEvidence {
    /// Per-function isolated coverage rows when coverage executed.
    pub coverage: Option<Vec<CoverageRow>>,
    /// Corroborated mutation observations emitted by the campaign.
    pub mutants: Vec<MutantReport>,
    /// Selected production functions whose spans yielded zero viable mutation sites.
    pub zero_mutant_functions: Vec<ZeroMutantFunction>,
}

/// Mutually exclusive execution evidence recorded for a run: either fast aggregate tests or coverage/mutation verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunEvidence {
    /// Aggregate test-only verification summary when fast test mode executed.
    FastTests(TestsReport),
    /// Isolated coverage and/or mutation evidence when verification mode executed.
    Verification(VerificationEvidence),
}

/// Confirmed evidence retained on a completed or incomplete run report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetainedEvidence {
    /// Mutually exclusive fast-test or verification evidence payload.
    pub detail: RunEvidence,
    /// Source-independent foundation checks attested for declaration changes.
    pub foundation_checks: Vec<NonBlankText>,
    /// Non-production files skipped cleanly during diff scoping.
    pub skipped: Vec<SkippedFile>,
}

impl RetainedEvidence {
    /// Construct an empty verification evidence container with no checks, rows, or skipped files.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            detail: RunEvidence::Verification(VerificationEvidence {
                coverage: None,
                mutants: Vec::new(),
                zero_mutant_functions: Vec::new(),
            }),
            foundation_checks: Vec::new(),
            skipped: Vec::new(),
        }
    }
}

/// Closed terminal status derived for a completed run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompletedStatus {
    /// Fast-test summary failed or lacked required test suites.
    Failed,
    /// All recorded checks, coverage rows, mutations, or fast tests passed.
    Passed,
    /// At least one coverage row remained uncovered or one mutant survived/remained open.
    Survived,
}

/// Validated internal state of a [`RunOutcome`].
#[derive(Clone, Debug, Eq, PartialEq)]
enum OutcomeState {
    /// Completed run with derived status, zero error diagnostic, and validated evidence.
    Completed {
        /// Confirmed verification or fast-test evidence from which `status` derives.
        evidence: RetainedEvidence,
        /// Terminal completed status uniquely derived from `evidence`.
        status: CompletedStatus,
    },
    /// Interrupted or failed run with optional nonblank diagnostic and retained confirmed evidence.
    Incomplete {
        /// Optional nonblank diagnostic explaining why the run did not complete.
        error: Option<NonBlankText>,
        /// Confirmed evidence retained before the interruption.
        evidence: RetainedEvidence,
    },
    /// Superseded run with required nonblank diagnostic and zero invalidated evidence.
    Superseded {
        /// Nonblank diagnostic recording the superseding edit.
        error: NonBlankText,
    },
}

/// Validate mutant-ID uniqueness, nonblank paths, witness validity, and disjointness from `zero_mutant_functions`.
fn validate_verification_evidence(
    verification: &VerificationEvidence,
) -> Result<(), RunOutcomeError> {
    let mut seen_ids = BTreeSet::new();
    let mut mutant_functions = BTreeSet::new();
    for row in &verification.mutants {
        if !seen_ids.insert(&row.id) {
            return Err(RunOutcomeError::DuplicateMutantId { id: row.id.clone() });
        }
        if row.file.as_inner().trim().is_empty() {
            return Err(RunOutcomeError::BlankFilePath);
        }
        if !is_valid_mutant_witness(row.evidence, &row.detail) {
            return Err(RunOutcomeError::InvalidMutantWitness { id: row.id.clone() });
        }
        mutant_functions.insert((&row.file, &row.function));
    }
    for zero in &verification.zero_mutant_functions {
        if zero.file.as_inner().trim().is_empty() {
            return Err(RunOutcomeError::BlankFilePath);
        }
        if mutant_functions.contains(&(&zero.file, &zero.function)) {
            return Err(RunOutcomeError::OverlappingMutantAndZeroMutantFunction {
                file: zero.file.clone(),
                function: zero.function.clone(),
            });
        }
    }
    Ok(())
}

/// Validate cross-mode retained evidence invariants shared by completed and incomplete outcomes.
fn validate_retained_evidence(evidence: &RetainedEvidence) -> Result<(), RunOutcomeError> {
    if evidence.skipped.iter().any(|entry| {
        entry
            .path
            .to_str()
            .is_none_or(|path| path.trim().is_empty())
    }) {
        return Err(RunOutcomeError::BlankSkippedPath);
    }
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow RunEvidence payload cleanly without ref patterns"
    )]
    match &evidence.detail {
        RunEvidence::FastTests(tests) => {
            if tests.missing.iter().any(|entry| entry.trim().is_empty()) {
                return Err(RunOutcomeError::BlankTestsMissingEntry);
            }
            Ok(())
        }
        RunEvidence::Verification(verification) => validate_verification_evidence(verification),
    }
}

/// Validated terminal outcome pairing closed [`Status`], diagnostic presence, and retained evidence.
///
/// Contradictory combinations (diagnostics on completed runs, superseded runs without diagnostics
/// or with invalidated evidence, empty completed runs, duplicate mutant IDs, overlapping mutant and
/// zero-mutant function claims, passing fast-test summaries without positive suite counts, mixed
/// fast-test and verification evidence, or statuses disagreeing with recorded evidence) are
/// unrepresentable by construction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunOutcome {
    /// Invariant-preserving internal state.
    state: OutcomeState,
}

impl RunOutcome {
    /// Derive a completed outcome (`Passed`, `Survived`, or `Failed`) from confirmed `evidence`.
    ///
    /// # Errors
    ///
    /// Returns [`RunOutcomeError::BlankFilePath`] when a mutant or zero-mutant record carries a
    /// whitespace-only path, [`RunOutcomeError::BlankSkippedPath`] when a skipped-file record has
    /// an empty or whitespace-only path, [`RunOutcomeError::BlankTestsMissingEntry`] when a
    /// fast-test summary contains a blank `missing` entry, [`RunOutcomeError::DuplicateMutantId`]
    /// when two mutant rows share an identifier, [`RunOutcomeError::InvalidMutantWitness`] when a
    /// mutant row lacks a valid witness payload,
    /// [`RunOutcomeError::OverlappingMutantAndZeroMutantFunction`] when a function appears in both
    /// `mutants` and `zero_mutant_functions`, [`RunOutcomeError::EmptyCompletedEvidence`] when
    /// verification evidence contains no coverage rows, mutants, zero-mutant records, foundation
    /// checks, or skipped files, or [`RunOutcomeError::PassingTestsMissingSuiteCounts`] when a
    /// passing fast-test summary reports zero unit tests or zero property tests.
    #[inline]
    pub fn completed(evidence: RetainedEvidence) -> Result<Self, RunOutcomeError> {
        validate_retained_evidence(&evidence)?;
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow RunEvidence payload cleanly without ref patterns"
        )]
        let kind = match &evidence.detail {
            RunEvidence::FastTests(tests) => CompletedEvidenceKind::from_fast_tests(
                tests.passed(),
                tests.unit_tests > 0 && tests.property_tests > 0,
            ),
            RunEvidence::Verification(verification) => {
                let has_open_coverage = verification
                    .coverage
                    .as_deref()
                    .is_some_and(|rows| rows.iter().any(|row| !row.passed()));
                let has_open_mutants = verification.mutants.iter().any(|row| !row.closed());
                let has_coverage = verification
                    .coverage
                    .as_deref()
                    .is_some_and(|rows| !rows.is_empty());
                let has_any = has_coverage
                    || !verification.mutants.is_empty()
                    || !verification.zero_mutant_functions.is_empty()
                    || !evidence.foundation_checks.is_empty()
                    || !evidence.skipped.is_empty();
                CompletedEvidenceKind::from_verification(
                    has_any,
                    has_open_coverage || has_open_mutants,
                )
            }
        };
        let status = match kind.classify() {
            CompletedClassification::Passed => CompletedStatus::Passed,
            CompletedClassification::Survived => CompletedStatus::Survived,
            CompletedClassification::Failed => CompletedStatus::Failed,
            CompletedClassification::EmptyEvidence => {
                return Err(RunOutcomeError::EmptyCompletedEvidence);
            }
            CompletedClassification::PassingTestsMissingCounts => {
                return Err(RunOutcomeError::PassingTestsMissingSuiteCounts);
            }
        };
        Ok(Self {
            state: OutcomeState::Completed { evidence, status },
        })
    }

    /// Construct an incomplete outcome with an optional nonblank diagnostic and validated evidence.
    ///
    /// # Errors
    ///
    /// Returns [`RunOutcomeError::BlankFilePath`] when a mutant or zero-mutant record carries a
    /// whitespace-only path, [`RunOutcomeError::BlankSkippedPath`] when a skipped-file record has
    /// an empty or whitespace-only path, [`RunOutcomeError::BlankTestsMissingEntry`] when a
    /// fast-test summary contains a blank `missing` entry, [`RunOutcomeError::DuplicateMutantId`]
    /// when two mutant rows share an identifier, [`RunOutcomeError::InvalidMutantWitness`] when a
    /// mutant row lacks a valid witness payload,
    /// [`RunOutcomeError::OverlappingMutantAndZeroMutantFunction`] when a function appears in both
    /// `mutants` and `zero_mutant_functions`, or
    /// [`RunOutcomeError::PassingTestsMissingSuiteCounts`] when a passing fast-test summary reports
    /// zero unit tests or zero property tests.
    #[inline]
    pub fn incomplete(
        error: Option<NonBlankText>,
        evidence: RetainedEvidence,
    ) -> Result<Self, RunOutcomeError> {
        validate_retained_evidence(&evidence)?;
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow RunEvidence payload cleanly without ref patterns"
        )]
        if let RunEvidence::FastTests(tests) = &evidence.detail
            && matches!(
                CompletedEvidenceKind::from_fast_tests(
                    tests.passed(),
                    tests.unit_tests > 0 && tests.property_tests > 0,
                )
                .classify(),
                CompletedClassification::PassingTestsMissingCounts
            )
        {
            return Err(RunOutcomeError::PassingTestsMissingSuiteCounts);
        }
        Ok(Self {
            state: OutcomeState::Incomplete { error, evidence },
        })
    }

    /// Construct a superseded outcome carrying a required nonblank diagnostic and zero evidence.
    #[inline]
    #[must_use]
    pub const fn superseded(error: NonBlankText) -> Self {
        Self {
            state: OutcomeState::Superseded { error },
        }
    }

    /// Return the closed terminal [`Status`] derived from this outcome.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> Status {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow OutcomeState fields cleanly without ref patterns"
        )]
        match &self.state {
            OutcomeState::Completed {
                evidence: _evidence,
                status: CompletedStatus::Failed,
            } => Status::Failed,
            OutcomeState::Completed {
                evidence: _evidence,
                status: CompletedStatus::Passed,
            } => Status::Passed,
            OutcomeState::Completed {
                evidence: _evidence,
                status: CompletedStatus::Survived,
            } => Status::Survived,
            OutcomeState::Incomplete {
                error: _error,
                evidence: _evidence,
            } => Status::Incomplete,
            OutcomeState::Superseded { error: _error } => Status::Superseded,
        }
    }

    /// Return the nonblank diagnostic when this outcome is incomplete (with a cause) or superseded.
    #[inline]
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow diagnostic text cleanly without ref patterns"
        )]
        match &self.state {
            OutcomeState::Completed {
                evidence: _evidence,
                status: _status,
            } => None,
            OutcomeState::Incomplete {
                error,
                evidence: _evidence,
            } => error.as_ref().map(|text| text.as_inner().as_str()),
            OutcomeState::Superseded { error } => Some(error.as_inner().as_str()),
        }
    }

    /// Return the retained evidence for completed or incomplete outcomes, or `None` when superseded.
    #[inline]
    #[must_use]
    pub const fn evidence(&self) -> Option<&RetainedEvidence> {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow retained evidence cleanly without ref patterns"
        )]
        match &self.state {
            OutcomeState::Completed {
                evidence,
                status: _status,
            } => Some(evidence),
            OutcomeState::Incomplete {
                error: _error,
                evidence,
            } => Some(evidence),
            OutcomeState::Superseded { error: _error } => None,
        }
    }
}

/// Clear unattested mutation, foundation, and aggregate test claims while preserving coverage, skipped, and zero-mutant records.
fn clear_unattested_claims(evidence: &mut RetainedEvidence) {
    evidence.foundation_checks.clear();
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow RunEvidence mutably without ref mut patterns"
    )]
    match &mut evidence.detail {
        RunEvidence::FastTests(_tests) => {
            evidence.detail = RunEvidence::Verification(VerificationEvidence::default());
        }
        RunEvidence::Verification(verification) => {
            verification.mutants.clear();
        }
    }
}

/// Typed foreground verification report returned by the driver and serialized at egress.
///
/// Terminal status, diagnostic presence, and retained evidence are enforced by [`RunOutcome`].
/// Session metadata (`working_tree`, `events`, and `selection`) remain optional or open on this
/// struct to represent pre-capture failures and arbitrary Git ref spellings; `driver::foreground`
/// populates `working_tree` and `events` before recording any completed outcome, and
/// `Journal::finish` verifies non-null `working_tree` and non-blank `selection`
/// at journal publication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunReport {
    /// Path to the append-only `events.jsonl` journal created for this run.
    pub events: Option<PathBuf>,
    /// Validated terminal outcome pairing status, diagnostic, and retained evidence.
    pub outcome: RunOutcome,
    /// Selected production functions and their attributable test suites.
    pub scope: Vec<ScopeEntry>,
    /// Explicit non-diff scope selector when `--function` or `--all-functions` was used.
    pub scope_request: Option<ScopeRequest>,
    /// Human-readable description of the requested scope or Git comparison.
    pub selection: String,
    /// Captured working tree Git object ID, or `None` if failure occurred before capture.
    pub working_tree: Option<GitTreeId>,
}

impl RunReport {
    /// Initialize an incomplete report carrying the canonical selection label and scope metadata for `request`.
    #[inline]
    #[must_use]
    pub(super) fn for_request(request: &Request<'_>) -> Self {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow Request::Functions cleanly without ref patterns"
        )]
        let selection = match request {
            Request::AllFunctions => "all public functions".to_owned(),
            Request::Diff(reference) => (*reference)
                .unwrap_or("HEAD versus working source")
                .to_owned(),
            Request::Functions(selectors) => selectors
                .iter()
                .map(|selector| format!("{} in {}", selector.identity(), selector.file()))
                .collect::<Vec<_>>()
                .join(", "),
        };
        Self {
            events: None,
            outcome: RunOutcome {
                state: OutcomeState::Incomplete {
                    error: None,
                    evidence: RetainedEvidence::empty(),
                },
            },
            scope: Vec::new(),
            scope_request: ScopeRequest::from_request(request),
            selection,
            working_tree: None,
        }
    }

    /// Record an incomplete diagnostic while retaining already-confirmed evidence.
    #[inline]
    pub(super) fn record_incomplete(&mut self, error: NonBlankText) {
        let placeholder = OutcomeState::Incomplete {
            error: None,
            evidence: RetainedEvidence::empty(),
        };
        let evidence = match mem::replace(&mut self.outcome.state, placeholder) {
            OutcomeState::Completed {
                evidence,
                status: _status,
            } => evidence,
            OutcomeState::Incomplete {
                error: _error,
                evidence,
            } => evidence,
            OutcomeState::Superseded { error: _error } => RetainedEvidence::empty(),
        };
        self.outcome = RunOutcome {
            state: OutcomeState::Incomplete {
                error: Some(error),
                evidence,
            },
        };
    }

    /// Record a superseded diagnostic and discard all evidence invalidated by newer edits.
    #[inline]
    pub(super) fn record_superseded(&mut self, error: NonBlankText) {
        self.outcome = RunOutcome::superseded(error);
    }

    /// Withdraw unattested mutation, foundation, and aggregate test claims without dropping the diagnostic.
    ///
    /// Transitions a completed outcome to incomplete because withdrawn claims may no longer support
    /// the prior completed verdict, while leaving superseded outcomes untouched.
    #[inline]
    pub(super) fn withdraw_unattested(&mut self) {
        let placeholder = OutcomeState::Incomplete {
            error: None,
            evidence: RetainedEvidence::empty(),
        };
        let next = match mem::replace(&mut self.outcome.state, placeholder) {
            OutcomeState::Completed {
                mut evidence,
                status: _status,
            } => {
                clear_unattested_claims(&mut evidence);
                OutcomeState::Incomplete {
                    error: None,
                    evidence,
                }
            }
            OutcomeState::Incomplete {
                error,
                mut evidence,
            } => {
                clear_unattested_claims(&mut evidence);
                OutcomeState::Incomplete { error, evidence }
            }
            OutcomeState::Superseded { error } => OutcomeState::Superseded { error },
        };
        self.outcome.state = next;
    }
}

impl Serialize for RunReport {
    #[inline]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'report> {
            #[serde(skip_serializing_if = "Option::is_none")]
            coverage: Option<&'report [CoverageRow]>,
            #[serde(skip_serializing_if = "Option::is_none")]
            error: Option<&'report str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            events: Option<&'report Path>,
            foundation_checks: &'report [NonBlankText],
            mutants: &'report [MutantReport],
            scope: &'report [ScopeEntry],
            #[serde(skip_serializing_if = "Option::is_none")]
            scope_request: Option<&'report ScopeRequest>,
            selection: &'report str,
            #[serde(skip_serializing_if = "<[_]>::is_empty")]
            skipped: &'report [SkippedFile],
            status: Status,
            #[serde(skip_serializing_if = "Option::is_none")]
            tests: Option<&'report TestsReport>,
            working_tree: Option<&'report GitTreeId>,
            #[serde(skip_serializing_if = "<[_]>::is_empty")]
            zero_mutant_functions: &'report [ZeroMutantFunction],
        }

        let evidence = self.outcome.evidence();
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow RunEvidence payload cleanly without ref patterns"
        )]
        let (coverage, mutants, tests, zero_mutant_functions) =
            match evidence.map(|retained| &retained.detail) {
                Some(RunEvidence::FastTests(summary)) => {
                    (None, [].as_slice(), Some(summary), [].as_slice())
                }
                Some(RunEvidence::Verification(verification)) => (
                    verification.coverage.as_deref(),
                    verification.mutants.as_slice(),
                    None,
                    verification.zero_mutant_functions.as_slice(),
                ),
                None => (None, [].as_slice(), None, [].as_slice()),
            };
        let foundation_checks = evidence.map_or([].as_slice(), |retained| {
            retained.foundation_checks.as_slice()
        });
        let skipped = evidence.map_or([].as_slice(), |retained| retained.skipped.as_slice());
        Wire {
            coverage,
            error: self.outcome.error(),
            events: self.events.as_deref(),
            foundation_checks,
            mutants,
            scope: self.scope.as_slice(),
            scope_request: self.scope_request.as_ref(),
            selection: self.selection.as_str(),
            skipped,
            status: self.outcome.status(),
            tests,
            working_tree: self.working_tree.as_ref(),
            zero_mutant_functions,
        }
        .serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    mod mutant_report {
        #![expect(
            clippy::expect_used,
            reason = "fixed test identifiers and locations are valid and JSON serialization is infallible"
        )]
        use super::super::{MutantReport, SourceLocation};
        use crate::mutation::MutantId;
        use crate::selection::FunctionIdentity;
        use crate::workspace::SourcePath;
        use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};
        use core::num::NonZeroUsize;
        use serde_json::{Value, json};

        fn sample_row(
            evidence: CheckEvidence,
            location: Option<SourceLocation>,
            detail: Value,
        ) -> MutantReport {
            MutantReport {
                detail,
                evidence,
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                function: FunctionIdentity::try_new("pkg::check".to_owned()).expect("valid fn"),
                id: MutantId::try_new("m-1".to_owned()).expect("valid mutant id"),
                location,
                original: ">".to_owned(),
                replacement: ">=".to_owned(),
            }
        }

        mod closed {
            use super::{CheckEvidence, PropertyOutcome, UnitOutcome, json, sample_row};

            #[test]
            fn derives_closure_from_evidence() {
                for (evidence, expected) in [
                    (CheckEvidence::Proof, true),
                    (CheckEvidence::Structure, true),
                    (CheckEvidence::EquivalentByLint, true),
                    (CheckEvidence::Open, false),
                    (
                        CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed),
                        true,
                    ),
                    (
                        CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived),
                        false,
                    ),
                    (
                        CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Killed),
                        false,
                    ),
                    (
                        CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Survived),
                        false,
                    ),
                ] {
                    assert_eq!(sample_row(evidence, None, json!("ok")).closed(), expected);
                }
            }
        }

        mod outcome {
            use super::{CheckEvidence, PropertyOutcome, UnitOutcome, json, sample_row};

            #[test]
            fn derives_outcome_label_from_evidence() {
                for (evidence, expected) in [
                    (CheckEvidence::EquivalentByLint, "equivalent_by_lint"),
                    (CheckEvidence::Open, "open"),
                    (CheckEvidence::Proof, "proof"),
                    (CheckEvidence::Structure, "structure"),
                    (
                        CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived),
                        "suites",
                    ),
                ] {
                    assert_eq!(sample_row(evidence, None, json!("ok")).outcome(), expected);
                }
            }
        }

        mod serialize {
            use super::{
                CheckEvidence, NonZeroUsize, PropertyOutcome, SourceLocation, UnitOutcome, json,
                sample_row,
            };

            #[test]
            fn serializes_optional_location_and_suite_labels_with_exact_wire_keys() {
                let line = NonZeroUsize::new(12).expect("12 > 0");
                let column = NonZeroUsize::new(9).expect("9 > 0");
                let suite_row = sample_row(
                    CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived),
                    Some(SourceLocation { column, line }),
                    json!({"unit": "ok"}),
                );
                let line_wire: usize = 12;
                let col_wire: usize = 9;
                assert_eq!(
                    serde_json::to_value(&suite_row).expect("serialize suite row"),
                    json!({
                        "id": "m-1",
                        "file": "src/lib.rs",
                        "line": line_wire,
                        "column": col_wire,
                        "function": "pkg::check",
                        "original": ">",
                        "replacement": ">=",
                        "outcome": "suites",
                        "unit": "killed",
                        "property": "survived",
                        "closed": false,
                        "evidence": {"suites": ["killed", "survived"]},
                        "detail": {"unit": "ok"},
                    })
                );

                let proof_row = sample_row(CheckEvidence::Proof, None, json!("verus failed"));
                assert_eq!(
                    serde_json::to_value(&proof_row).expect("serialize proof row"),
                    json!({
                        "id": "m-1",
                        "file": "src/lib.rs",
                        "function": "pkg::check",
                        "original": ">",
                        "replacement": ">=",
                        "outcome": "proof",
                        "closed": true,
                        "evidence": "proof",
                        "detail": "verus failed",
                    })
                );
            }
        }
    }

    mod scope_request {
        mod from_request {
            #![expect(
                clippy::expect_used,
                reason = "fixed test selectors are valid and JSON serialization is infallible"
            )]
            use super::super::super::{ScopeFunctionRequest, ScopeRequest};
            use crate::driver::{FunctionSelector, FunctionSelectors, Request};
            use serde_json::json;

            #[test]
            fn projects_all_request_variants_with_exact_wire_schema() {
                assert_eq!(ScopeRequest::from_request(&Request::Diff(None)), None);
                assert_eq!(
                    ScopeRequest::from_request(&Request::Diff(Some("HEAD"))),
                    None
                );

                let all = ScopeRequest::from_request(&Request::AllFunctions)
                    .expect("all-functions request");
                assert_eq!(all, ScopeRequest::AllFunctions);
                assert_eq!(
                    serde_json::to_value(&all).expect("serialize all"),
                    json!({"kind": "all-functions"})
                );

                let single =
                    ScopeRequest::from_request(&Request::Functions(FunctionSelectors::single(
                        FunctionSelector::try_new("./src//lib.rs", "demo").expect("valid"),
                    )))
                    .expect("single function request");
                assert_eq!(
                    single,
                    ScopeRequest::Function {
                        file: "./src//lib.rs".to_owned(),
                        function: "demo".to_owned(),
                    }
                );
                assert_eq!(
                    serde_json::to_value(&single).expect("serialize single"),
                    json!({"kind": "function", "file": "./src//lib.rs", "function": "demo"})
                );

                let mut batch = FunctionSelectors::single(
                    FunctionSelector::try_new("src/b.rs", "beta").expect("valid"),
                );
                assert!(
                    batch.insert(FunctionSelector::try_new("src/a.rs", "alpha").expect("valid"))
                );
                let multi = ScopeRequest::from_request(&Request::Functions(batch))
                    .expect("multi function request");
                assert_eq!(
                    multi,
                    ScopeRequest::Functions {
                        functions: vec![
                            ScopeFunctionRequest {
                                file: "src/a.rs".to_owned(),
                                function: "alpha".to_owned(),
                            },
                            ScopeFunctionRequest {
                                file: "src/b.rs".to_owned(),
                                function: "beta".to_owned(),
                            },
                        ],
                    }
                );
                assert_eq!(
                    serde_json::to_value(&multi).expect("serialize multi"),
                    json!({
                        "kind": "functions",
                        "functions": [
                            {"file": "src/a.rs", "function": "alpha"},
                            {"file": "src/b.rs", "function": "beta"},
                        ],
                    })
                );
            }
        }
    }

    mod zero_mutant_function {
        mod no_viable_sites {
            #![expect(
                clippy::expect_used,
                reason = "fixed test identifiers are valid and JSON serialization is infallible"
            )]
            use super::super::super::{ZeroMutantFunction, ZeroMutantReason};
            use crate::selection::FunctionIdentity;
            use crate::workspace::SourcePath;
            use serde_json::json;

            #[test]
            fn constructs_and_serializes_with_exact_wire_reason() {
                let entry = ZeroMutantFunction::no_viable_sites(
                    SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                    FunctionIdentity::try_new("pkg::noop".to_owned()).expect("valid fn"),
                );
                assert_eq!(entry.reason, ZeroMutantReason::NoViableMutationSites);
                assert_eq!(entry.reason.as_str(), "no viable mutation sites");
                assert_eq!(
                    serde_json::to_value(&entry).expect("serialize zero mutant"),
                    json!({
                        "file": "src/lib.rs",
                        "function": "pkg::noop",
                        "reason": "no viable mutation sites",
                    })
                );
            }
        }
    }

    mod retained_evidence {
        mod empty {
            use super::super::super::{RetainedEvidence, RunEvidence, VerificationEvidence};

            #[test]
            fn constructs_empty_verification_evidence_with_no_checks_or_skips() {
                let empty = RetainedEvidence::empty();
                assert_eq!(
                    empty,
                    RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: None,
                            mutants: Vec::new(),
                            zero_mutant_functions: Vec::new(),
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    }
                );
            }
        }
    }

    mod run_outcome {
        #![expect(
            clippy::expect_used,
            reason = "fixed test identifiers and diagnostics are valid"
        )]
        use super::super::{
            MutantReport, RetainedEvidence, RunEvidence, RunOutcome, RunOutcomeError, SkipReason,
            SkippedFile, VerificationEvidence, ZeroMutantFunction,
        };
        use crate::coverage::{
            AxisCoverage, CombinedCoverage, CoverageDetail, CoverageRow, FunctionHit, LineSpan,
            Metrics, SuiteCoverage, TestBatchFailure, TestsReport,
        };
        use crate::mutation::MutantId;
        use crate::selection::{FunctionIdentity, TestName};
        use crate::workspace::{PackageName, SourcePath, TargetName};
        use crate::{CheckEvidence, NonBlankText, PropertyOutcome, Status, UnitOutcome};
        use serde_json::json;
        use std::path::PathBuf;

        fn complete_metrics() -> Metrics {
            Metrics {
                branches: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                function: FunctionHit::Hit,
                lines: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                regions: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
            }
        }

        fn coverage_row(passed: bool) -> CoverageRow {
            let unit = if passed {
                SuiteCoverage::Measured {
                    metrics: complete_metrics(),
                    tests_run: vec![TestName::try_new("tests::f::ok".to_owned()).expect("valid")],
                }
            } else {
                SuiteCoverage::NoMatchingTests
            };
            let property = if passed {
                SuiteCoverage::Measured {
                    metrics: complete_metrics(),
                    tests_run: vec![
                        TestName::try_new("proptests::f::ok".to_owned()).expect("valid"),
                    ],
                }
            } else {
                SuiteCoverage::NoMatchingTests
            };
            CoverageRow {
                detail: CoverageDetail::Public {
                    combined: if passed {
                        CombinedCoverage::Measured(complete_metrics())
                    } else {
                        CombinedCoverage::NoMatchingTests
                    },
                    property,
                    unit,
                },
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                function: FunctionIdentity::try_new("pkg::f".to_owned()).expect("valid fn"),
                package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                span_lines: LineSpan::try_new(1, 3).expect("valid span"),
                target: TargetName::try_new("pkg".to_owned()).expect("valid target"),
            }
        }

        fn mutant_row(evidence: CheckEvidence) -> MutantReport {
            MutantReport {
                detail: json!("witness"),
                evidence,
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                function: FunctionIdentity::try_new("pkg::f".to_owned()).expect("valid fn"),
                id: MutantId::try_new("m-1".to_owned()).expect("valid id"),
                location: None,
                original: ">".to_owned(),
                replacement: ">=".to_owned(),
            }
        }

        fn non_blank(text: &str) -> NonBlankText {
            NonBlankText::try_new(text.to_owned()).expect("non-blank")
        }

        fn passing_fast_evidence() -> RetainedEvidence {
            RetainedEvidence {
                detail: RunEvidence::FastTests(TestsReport {
                    failures: Vec::new(),
                    missing: Vec::new(),
                    property_tests: 1,
                    unit_tests: 1,
                }),
                foundation_checks: Vec::new(),
                skipped: Vec::new(),
            }
        }

        fn failing_fast_evidence() -> RetainedEvidence {
            RetainedEvidence {
                detail: RunEvidence::FastTests(TestsReport {
                    failures: vec![TestBatchFailure {
                        incomplete_tests: None,
                        output: "boom".to_owned(),
                        package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                        target: "pkg".to_owned(),
                        tests: 1,
                    }],
                    missing: Vec::new(),
                    property_tests: 0,
                    unit_tests: 1,
                }),
                foundation_checks: Vec::new(),
                skipped: Vec::new(),
            }
        }

        mod completed {
            use super::{
                CheckEvidence, FunctionIdentity, MutantId, PathBuf, PropertyOutcome,
                RetainedEvidence, RunEvidence, RunOutcome, RunOutcomeError, SkipReason,
                SkippedFile, SourcePath, Status, TestsReport, UnitOutcome, VerificationEvidence,
                ZeroMutantFunction, coverage_row, failing_fast_evidence, mutant_row, non_blank,
                passing_fast_evidence,
            };

            #[test]
            fn derives_passed_and_survived_from_verification_evidence() {
                assert_eq!(
                    RunOutcome::completed(RetainedEvidence::empty()),
                    Err(RunOutcomeError::EmptyCompletedEvidence)
                );
                assert_eq!(
                    RunOutcome::completed(RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: Some(Vec::new()),
                            mutants: Vec::new(),
                            zero_mutant_functions: Vec::new(),
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    }),
                    Err(RunOutcomeError::EmptyCompletedEvidence)
                );

                for passing_evidence in [
                    RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: Some(vec![coverage_row(true)]),
                            mutants: Vec::new(),
                            zero_mutant_functions: Vec::new(),
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    },
                    RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: None,
                            mutants: vec![mutant_row(CheckEvidence::Proof)],
                            zero_mutant_functions: Vec::new(),
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    },
                    RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: None,
                            mutants: Vec::new(),
                            zero_mutant_functions: vec![ZeroMutantFunction::no_viable_sites(
                                SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                                FunctionIdentity::try_new("pkg::noop".to_owned()).expect("valid"),
                            )],
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    },
                    RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence::default()),
                        foundation_checks: vec![non_blank("cargo check")],
                        skipped: Vec::new(),
                    },
                    RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence::default()),
                        foundation_checks: Vec::new(),
                        skipped: vec![SkippedFile {
                            path: PathBuf::from("README.md"),
                            reason: SkipReason::AuxiliaryNonRustFile,
                        }],
                    },
                ] {
                    let outcome =
                        RunOutcome::completed(passing_evidence.clone()).expect("valid passing");
                    assert_eq!(outcome.status(), Status::Passed);
                    assert_eq!(outcome.error(), None);
                    assert_eq!(outcome.evidence(), Some(&passing_evidence));
                }

                for survived_evidence in [
                    RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: Some(vec![coverage_row(false)]),
                            mutants: Vec::new(),
                            zero_mutant_functions: Vec::new(),
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    },
                    RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: Some(vec![coverage_row(true)]),
                            mutants: vec![mutant_row(CheckEvidence::Suites(
                                UnitOutcome::Killed,
                                PropertyOutcome::Survived,
                            ))],
                            zero_mutant_functions: Vec::new(),
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    },
                ] {
                    let outcome =
                        RunOutcome::completed(survived_evidence.clone()).expect("valid survived");
                    assert_eq!(outcome.status(), Status::Survived);
                    assert_eq!(outcome.error(), None);
                    assert_eq!(outcome.evidence(), Some(&survived_evidence));
                }
            }

            #[test]
            fn rejects_duplicate_mutant_ids_and_overlapping_zero_mutant_functions() {
                let first = mutant_row(CheckEvidence::Proof);
                let duplicate = RetainedEvidence {
                    detail: RunEvidence::Verification(VerificationEvidence {
                        coverage: None,
                        mutants: vec![first.clone(), first.clone()],
                        zero_mutant_functions: Vec::new(),
                    }),
                    foundation_checks: Vec::new(),
                    skipped: Vec::new(),
                };
                assert_eq!(
                    RunOutcome::completed(duplicate),
                    Err(RunOutcomeError::DuplicateMutantId {
                        id: MutantId::try_new("m-1".to_owned()).expect("id"),
                    })
                );

                let overlapping = RetainedEvidence {
                    detail: RunEvidence::Verification(VerificationEvidence {
                        coverage: None,
                        mutants: vec![first.clone()],
                        zero_mutant_functions: vec![ZeroMutantFunction::no_viable_sites(
                            SourcePath::try_new("src/lib.rs".to_owned()).expect("path"),
                            FunctionIdentity::try_new("pkg::f".to_owned()).expect("fn"),
                        )],
                    }),
                    foundation_checks: Vec::new(),
                    skipped: Vec::new(),
                };
                assert_eq!(
                    RunOutcome::completed(overlapping),
                    Err(RunOutcomeError::OverlappingMutantAndZeroMutantFunction {
                        file: SourcePath::try_new("src/lib.rs".to_owned()).expect("path"),
                        function: FunctionIdentity::try_new("pkg::f".to_owned()).expect("fn"),
                    })
                );

                // Disjoint (file, function) pairs with matching file or matching function remain valid.
                let disjoint = RetainedEvidence {
                    detail: RunEvidence::Verification(VerificationEvidence {
                        coverage: None,
                        mutants: vec![first],
                        zero_mutant_functions: vec![
                            ZeroMutantFunction::no_viable_sites(
                                SourcePath::try_new("src/lib.rs".to_owned()).expect("path"),
                                FunctionIdentity::try_new("pkg::other".to_owned()).expect("fn"),
                            ),
                            ZeroMutantFunction::no_viable_sites(
                                SourcePath::try_new("src/other.rs".to_owned()).expect("path"),
                                FunctionIdentity::try_new("pkg::f".to_owned()).expect("fn"),
                            ),
                        ],
                    }),
                    foundation_checks: Vec::new(),
                    skipped: Vec::new(),
                };
                assert_eq!(
                    RunOutcome::completed(disjoint).expect("disjoint").status(),
                    Status::Passed
                );
            }

            #[test]
            fn rejects_invalid_mutant_witnesses_and_accepts_structure_arrays() {
                let numeric: i32 = 42;
                for bad_detail in [
                    serde_json::json!(numeric),
                    serde_json::json!(""),
                    serde_json::json!("   "),
                    serde_json::json!({}),
                    serde_json::json!([{"message": "not structure"}]),
                ] {
                    let mut invalid_witness = mutant_row(CheckEvidence::Proof);
                    invalid_witness.detail = bad_detail;
                    assert_eq!(
                        RunOutcome::completed(RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: vec![invalid_witness],
                                zero_mutant_functions: Vec::new(),
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        }),
                        Err(RunOutcomeError::InvalidMutantWitness {
                            id: MutantId::try_new("m-1".to_owned()).expect("id"),
                        })
                    );
                }

                let mut structure_row = mutant_row(CheckEvidence::Structure);
                structure_row.detail = serde_json::json!([{"message": "compiler error"}]);
                assert_eq!(
                    RunOutcome::completed(RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: None,
                            mutants: vec![structure_row],
                            zero_mutant_functions: Vec::new(),
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    })
                    .expect("structure diagnostic array")
                    .status(),
                    Status::Passed
                );
            }

            #[test]
            fn rejects_blank_file_paths_blank_skipped_paths_and_blank_tests_missing_entries() {
                let mut blank_mutant = mutant_row(CheckEvidence::Proof);
                blank_mutant.file = SourcePath::try_new(" ".to_owned()).expect("space path");
                assert_eq!(
                    RunOutcome::completed(RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: None,
                            mutants: vec![blank_mutant],
                            zero_mutant_functions: Vec::new(),
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    }),
                    Err(RunOutcomeError::BlankFilePath)
                );

                assert_eq!(
                    RunOutcome::completed(RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: None,
                            mutants: Vec::new(),
                            zero_mutant_functions: vec![ZeroMutantFunction::no_viable_sites(
                                SourcePath::try_new(" ".to_owned()).expect("space path"),
                                FunctionIdentity::try_new("pkg::f".to_owned()).expect("fn"),
                            )],
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    }),
                    Err(RunOutcomeError::BlankFilePath)
                );

                for bad_skip in ["", "   "] {
                    assert_eq!(
                        RunOutcome::completed(RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence::default()),
                            foundation_checks: Vec::new(),
                            skipped: vec![SkippedFile {
                                path: PathBuf::from(bad_skip),
                                reason: SkipReason::AuxiliaryNonRustFile,
                            }],
                        }),
                        Err(RunOutcomeError::BlankSkippedPath)
                    );
                }

                assert_eq!(
                    RunOutcome::completed(RetainedEvidence {
                        detail: RunEvidence::FastTests(TestsReport {
                            failures: Vec::new(),
                            missing: vec!["   ".to_owned()],
                            property_tests: 1,
                            unit_tests: 1,
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    }),
                    Err(RunOutcomeError::BlankTestsMissingEntry)
                );
            }

            #[test]
            fn derives_passed_and_failed_from_fast_tests_and_rejects_zero_counts() {
                let pass_evidence = passing_fast_evidence();
                let passed = RunOutcome::completed(pass_evidence.clone()).expect("valid passed");
                assert_eq!(passed.status(), Status::Passed);
                assert_eq!(passed.error(), None);
                assert_eq!(passed.evidence(), Some(&pass_evidence));

                let failed_evidence = failing_fast_evidence();
                let failed = RunOutcome::completed(failed_evidence.clone()).expect("valid failed");
                assert_eq!(failed.status(), Status::Failed);
                assert_eq!(failed.error(), None);
                assert_eq!(failed.evidence(), Some(&failed_evidence));

                for (unit_tests, property_tests) in [(0, 0), (0, 1), (1, 0)] {
                    let zero_count = RetainedEvidence {
                        detail: RunEvidence::FastTests(TestsReport {
                            failures: Vec::new(),
                            missing: Vec::new(),
                            property_tests,
                            unit_tests,
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    };
                    assert_eq!(
                        RunOutcome::completed(zero_count),
                        Err(RunOutcomeError::PassingTestsMissingSuiteCounts)
                    );
                }
            }
        }

        mod error {
            use super::{
                RetainedEvidence, RunOutcome, failing_fast_evidence, non_blank,
                passing_fast_evidence,
            };

            #[test]
            fn returns_diagnostic_only_for_diagnosed_incomplete_and_superseded_outcomes() {
                let passed = RunOutcome::completed(passing_fast_evidence()).expect("passed");
                let failed = RunOutcome::completed(failing_fast_evidence()).expect("failed");
                let undiagnosed =
                    RunOutcome::incomplete(None, RetainedEvidence::empty()).expect("incomplete");
                let diagnosed = RunOutcome::incomplete(
                    Some(non_blank("interrupted")),
                    RetainedEvidence::empty(),
                )
                .expect("incomplete");
                let superseded = RunOutcome::superseded(non_blank("superseded: edit"));

                assert_eq!(passed.error(), None);
                assert_eq!(failed.error(), None);
                assert_eq!(undiagnosed.error(), None);
                assert_eq!(diagnosed.error(), Some("interrupted"));
                assert_eq!(superseded.error(), Some("superseded: edit"));
            }
        }

        mod evidence {
            use super::{
                RetainedEvidence, RunOutcome, failing_fast_evidence, non_blank,
                passing_fast_evidence,
            };

            #[test]
            fn returns_retained_evidence_for_completed_and_incomplete_and_none_for_superseded() {
                let pass_ev = passing_fast_evidence();
                let fail_ev = failing_fast_evidence();
                let inc_ev = RetainedEvidence {
                    foundation_checks: vec![non_blank("cargo check")],
                    ..RetainedEvidence::empty()
                };

                assert_eq!(
                    RunOutcome::completed(pass_ev.clone())
                        .expect("passed")
                        .evidence(),
                    Some(&pass_ev)
                );
                assert_eq!(
                    RunOutcome::completed(fail_ev.clone())
                        .expect("failed")
                        .evidence(),
                    Some(&fail_ev)
                );
                assert_eq!(
                    RunOutcome::incomplete(Some(non_blank("cause")), inc_ev.clone())
                        .expect("incomplete")
                        .evidence(),
                    Some(&inc_ev)
                );
                assert_eq!(RunOutcome::superseded(non_blank("edit")).evidence(), None);
            }
        }

        mod incomplete {
            use super::{
                CheckEvidence, FunctionIdentity, MutantId, PathBuf, RetainedEvidence, RunEvidence,
                RunOutcome, RunOutcomeError, SkipReason, SkippedFile, SourcePath, Status,
                TestsReport, VerificationEvidence, ZeroMutantFunction, failing_fast_evidence,
                mutant_row, non_blank, passing_fast_evidence,
            };

            #[test]
            fn preserves_optional_diagnostic_and_rejects_contradictory_retained_evidence() {
                let empty = RetainedEvidence::empty();
                let without_error = RunOutcome::incomplete(None, empty.clone()).expect("empty");
                assert_eq!(without_error.status(), Status::Incomplete);
                assert_eq!(without_error.error(), None);
                assert_eq!(without_error.evidence(), Some(&empty));

                let retained = RetainedEvidence {
                    foundation_checks: vec![non_blank("cargo check")],
                    ..RetainedEvidence::empty()
                };
                let with_error =
                    RunOutcome::incomplete(Some(non_blank("interrupted")), retained.clone())
                        .expect("retained");
                assert_eq!(with_error.status(), Status::Incomplete);
                assert_eq!(with_error.error(), Some("interrupted"));
                assert_eq!(with_error.evidence(), Some(&retained));

                assert_eq!(
                    RunOutcome::incomplete(None, passing_fast_evidence())
                        .expect("valid passing fast tests")
                        .status(),
                    Status::Incomplete
                );
                assert_eq!(
                    RunOutcome::incomplete(None, failing_fast_evidence())
                        .expect("failing fast tests")
                        .status(),
                    Status::Incomplete
                );

                for (unit_tests, property_tests) in [(0, 0), (0, 1), (1, 0)] {
                    let zero_count = RetainedEvidence {
                        detail: RunEvidence::FastTests(TestsReport {
                            failures: Vec::new(),
                            missing: Vec::new(),
                            property_tests,
                            unit_tests,
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    };
                    assert_eq!(
                        RunOutcome::incomplete(Some(non_blank("cause")), zero_count),
                        Err(RunOutcomeError::PassingTestsMissingSuiteCounts)
                    );
                }

                let first = mutant_row(CheckEvidence::Proof);
                assert_eq!(
                    RunOutcome::incomplete(
                        None,
                        RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: vec![first.clone(), first.clone()],
                                zero_mutant_functions: Vec::new(),
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        },
                    ),
                    Err(RunOutcomeError::DuplicateMutantId {
                        id: MutantId::try_new("m-1".to_owned()).expect("id"),
                    })
                );
                assert_eq!(
                    RunOutcome::incomplete(
                        None,
                        RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: vec![first],
                                zero_mutant_functions: vec![ZeroMutantFunction::no_viable_sites(
                                    SourcePath::try_new("src/lib.rs".to_owned()).expect("path"),
                                    FunctionIdentity::try_new("pkg::f".to_owned()).expect("fn"),
                                )],
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        },
                    ),
                    Err(RunOutcomeError::OverlappingMutantAndZeroMutantFunction {
                        file: SourcePath::try_new("src/lib.rs".to_owned()).expect("path"),
                        function: FunctionIdentity::try_new("pkg::f".to_owned()).expect("fn"),
                    })
                );
            }

            #[test]
            fn rejects_invalid_mutant_witness_on_incomplete_outcome() {
                let numeric: i32 = 42;
                let mut bad_witness = mutant_row(CheckEvidence::Proof);
                bad_witness.detail = serde_json::json!(numeric);
                assert_eq!(
                    RunOutcome::incomplete(
                        None,
                        RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: vec![bad_witness],
                                zero_mutant_functions: Vec::new(),
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        },
                    ),
                    Err(RunOutcomeError::InvalidMutantWitness {
                        id: MutantId::try_new("m-1".to_owned()).expect("id"),
                    })
                );

                let mut blank_mutant = mutant_row(CheckEvidence::Proof);
                blank_mutant.file = SourcePath::try_new(" ".to_owned()).expect("space path");
                assert_eq!(
                    RunOutcome::incomplete(
                        None,
                        RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: vec![blank_mutant],
                                zero_mutant_functions: Vec::new(),
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        },
                    ),
                    Err(RunOutcomeError::BlankFilePath)
                );
                assert_eq!(
                    RunOutcome::incomplete(
                        None,
                        RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: Vec::new(),
                                zero_mutant_functions: vec![ZeroMutantFunction::no_viable_sites(
                                    SourcePath::try_new(" ".to_owned()).expect("space path"),
                                    FunctionIdentity::try_new("pkg::f".to_owned()).expect("fn"),
                                )],
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        },
                    ),
                    Err(RunOutcomeError::BlankFilePath)
                );
                assert_eq!(
                    RunOutcome::incomplete(
                        None,
                        RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence::default()),
                            foundation_checks: Vec::new(),
                            skipped: vec![SkippedFile {
                                path: PathBuf::from("  "),
                                reason: SkipReason::AuxiliaryNonRustFile,
                            }],
                        },
                    ),
                    Err(RunOutcomeError::BlankSkippedPath)
                );
                assert_eq!(
                    RunOutcome::incomplete(
                        None,
                        RetainedEvidence {
                            detail: RunEvidence::FastTests(TestsReport {
                                failures: Vec::new(),
                                missing: vec![" ".to_owned()],
                                property_tests: 1,
                                unit_tests: 1,
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        },
                    ),
                    Err(RunOutcomeError::BlankTestsMissingEntry)
                );
            }
        }

        mod status {
            use super::{
                CheckEvidence, PropertyOutcome, RetainedEvidence, RunEvidence, RunOutcome, Status,
                UnitOutcome, VerificationEvidence, failing_fast_evidence, mutant_row, non_blank,
                passing_fast_evidence,
            };

            #[test]
            fn projects_all_five_closed_statuses() {
                let passed = RunOutcome::completed(passing_fast_evidence()).expect("passed");
                let survived = RunOutcome::completed(RetainedEvidence {
                    detail: RunEvidence::Verification(VerificationEvidence {
                        coverage: None,
                        mutants: vec![mutant_row(CheckEvidence::Suites(
                            UnitOutcome::Survived,
                            PropertyOutcome::Killed,
                        ))],
                        zero_mutant_functions: Vec::new(),
                    }),
                    foundation_checks: Vec::new(),
                    skipped: Vec::new(),
                })
                .expect("survived");
                let failed = RunOutcome::completed(failing_fast_evidence()).expect("failed");
                let incomplete =
                    RunOutcome::incomplete(None, RetainedEvidence::empty()).expect("incomplete");
                let superseded = RunOutcome::superseded(non_blank("superseded"));

                assert_eq!(passed.status(), Status::Passed);
                assert_eq!(survived.status(), Status::Survived);
                assert_eq!(failed.status(), Status::Failed);
                assert_eq!(incomplete.status(), Status::Incomplete);
                assert_eq!(superseded.status(), Status::Superseded);
            }
        }

        mod superseded {
            use super::{RunOutcome, Status, non_blank};

            #[test]
            fn constructs_superseded_outcome_with_diagnostic_and_no_evidence() {
                let outcome = RunOutcome::superseded(non_blank("superseded: newer edit"));
                assert_eq!(outcome.status(), Status::Superseded);
                assert_eq!(outcome.error(), Some("superseded: newer edit"));
                assert_eq!(outcome.evidence(), None);
            }
        }
    }

    mod run_report {
        #![expect(
            clippy::expect_used,
            reason = "fixed test report fixtures are valid and JSON serialization is infallible"
        )]
        use super::super::{
            MutantReport, RetainedEvidence, RunEvidence, RunOutcome, RunReport, ScopeEntry,
            ScopeFunctionRequest, ScopeRequest, SkipReason, SkippedFile, VerificationEvidence,
            ZeroMutantFunction,
        };
        use crate::checkout::GitTreeId;
        use crate::coverage::{
            AxisCoverage, CombinedCoverage, CoverageDetail, CoverageRow, FunctionHit, LineSpan,
            Metrics, SuiteCoverage, TestsReport,
        };
        use crate::driver::{FunctionSelector, FunctionSelectors, Request};
        use crate::mutation::MutantId;
        use crate::selection::{FunctionIdentity, TestName, TestPrefix};
        use crate::workspace::{PackageName, SourcePath, TargetName};
        use crate::{CheckEvidence, NonBlankText, Status};
        use serde_json::json;
        use std::path::PathBuf;

        fn non_blank(text: &str) -> NonBlankText {
            NonBlankText::try_new(text.to_owned()).expect("non-blank")
        }

        fn sample_tree() -> GitTreeId {
            GitTreeId::try_new("0123456789abcdef0123456789abcdef01234567".to_owned())
                .expect("valid git tree id")
        }

        fn complete_metrics() -> Metrics {
            Metrics {
                branches: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                function: FunctionHit::Hit,
                lines: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                regions: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
            }
        }

        fn populated_coverage_evidence() -> RetainedEvidence {
            let file = SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path");
            let demo_fn = FunctionIdentity::try_new("pkg::demo".to_owned()).expect("valid fn");
            let noop_fn = FunctionIdentity::try_new("pkg::noop".to_owned()).expect("valid fn");
            let package = PackageName::try_new("pkg".to_owned()).expect("valid pkg");
            let target = TargetName::try_new("pkg".to_owned()).expect("valid target");
            let unit_test = TestName::try_new("tests::demo::unit_case".to_owned()).expect("valid");
            let prop_test =
                TestName::try_new("proptests::demo::prop_case".to_owned()).expect("valid");
            RetainedEvidence {
                detail: RunEvidence::Verification(VerificationEvidence {
                    coverage: Some(vec![CoverageRow {
                        detail: CoverageDetail::Public {
                            combined: CombinedCoverage::Measured(complete_metrics()),
                            property: SuiteCoverage::Measured {
                                metrics: complete_metrics(),
                                tests_run: vec![prop_test],
                            },
                            unit: SuiteCoverage::Measured {
                                metrics: complete_metrics(),
                                tests_run: vec![unit_test],
                            },
                        },
                        file: file.clone(),
                        function: demo_fn.clone(),
                        package,
                        span_lines: LineSpan::try_new(1, 5).expect("valid span"),
                        target,
                    }]),
                    mutants: vec![MutantReport {
                        detail: json!("proof witness"),
                        evidence: CheckEvidence::Proof,
                        file: file.clone(),
                        function: demo_fn,
                        id: MutantId::try_new("m-1".to_owned()).expect("valid id"),
                        location: None,
                        original: ">".to_owned(),
                        replacement: ">=".to_owned(),
                    }],
                    zero_mutant_functions: vec![ZeroMutantFunction::no_viable_sites(file, noop_fn)],
                }),
                foundation_checks: vec![non_blank("cargo check")],
                skipped: vec![SkippedFile {
                    path: PathBuf::from("README.md"),
                    reason: SkipReason::AuxiliaryNonRustFile,
                }],
            }
        }

        fn populated_coverage_report() -> RunReport {
            let file = SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path");
            let demo_fn = FunctionIdentity::try_new("pkg::demo".to_owned()).expect("valid fn");
            let noop_fn = FunctionIdentity::try_new("pkg::noop".to_owned()).expect("valid fn");
            let package = PackageName::try_new("pkg".to_owned()).expect("valid pkg");
            let target = TargetName::try_new("pkg".to_owned()).expect("valid target");
            let unit_prefix = TestPrefix::try_new("tests::demo::".to_owned()).expect("valid");
            let prop_prefix = TestPrefix::try_new("proptests::demo::".to_owned()).expect("valid");
            let noop_unit = TestPrefix::try_new("tests::noop::".to_owned()).expect("valid");
            let noop_prop = TestPrefix::try_new("proptests::noop::".to_owned()).expect("valid");
            let mut report = RunReport::for_request(&Request::Diff(Some("HEAD")));
            report.outcome =
                RunOutcome::completed(populated_coverage_evidence()).expect("valid passed");
            report.working_tree = Some(sample_tree());
            report.scope.push(ScopeEntry {
                file: file.clone(),
                function: demo_fn,
                name: "demo".to_owned(),
                package: package.clone(),
                property_prefixes: vec![prop_prefix],
                target: target.clone(),
                unit_prefixes: vec![unit_prefix],
            });
            report.scope.push(ScopeEntry {
                file,
                function: noop_fn,
                name: "noop".to_owned(),
                package,
                property_prefixes: vec![noop_prop],
                target,
                unit_prefixes: vec![noop_unit],
            });
            report.events = Some(PathBuf::from("target/rti/run-1/events.jsonl"));
            report
        }

        fn populated_fast_evidence() -> RetainedEvidence {
            RetainedEvidence {
                detail: RunEvidence::FastTests(TestsReport {
                    failures: Vec::new(),
                    missing: Vec::new(),
                    property_tests: 1,
                    unit_tests: 1,
                }),
                foundation_checks: Vec::new(),
                skipped: Vec::new(),
            }
        }

        fn populated_fast_report() -> RunReport {
            let file = SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path");
            let function = FunctionIdentity::try_new("pkg::demo".to_owned()).expect("valid fn");
            let package = PackageName::try_new("pkg".to_owned()).expect("valid pkg");
            let target = TargetName::try_new("pkg".to_owned()).expect("valid target");
            let unit_prefix = TestPrefix::try_new("tests::demo::".to_owned()).expect("valid");
            let prop_prefix = TestPrefix::try_new("proptests::demo::".to_owned()).expect("valid");
            let mut report = RunReport::for_request(&Request::AllFunctions);
            report.outcome =
                RunOutcome::completed(populated_fast_evidence()).expect("valid fast passed");
            report.working_tree = Some(sample_tree());
            report.scope.push(ScopeEntry {
                file,
                function,
                name: "demo".to_owned(),
                package,
                property_prefixes: vec![prop_prefix],
                target,
                unit_prefixes: vec![unit_prefix],
            });
            report.events = Some(PathBuf::from("target/rti/run-2/events.jsonl"));
            report
        }

        mod for_request {
            use super::{
                FunctionSelector, FunctionSelectors, Request, RunReport, ScopeFunctionRequest,
                ScopeRequest, Status, json,
            };

            #[test]
            fn initializes_selection_scope_request_and_exact_default_wire_shape() {
                let default_diff = RunReport::for_request(&Request::Diff(None));
                assert_eq!(default_diff.selection, "HEAD versus working source");
                assert_eq!(default_diff.scope_request, None);
                assert_eq!(default_diff.outcome.status(), Status::Incomplete);
                assert_eq!(
                    serde_json::to_value(&default_diff).expect("serialize default diff"),
                    json!({
                        "status": "incomplete",
                        "selection": "HEAD versus working source",
                        "working_tree": null,
                        "scope": [],
                        "mutants": [],
                        "foundation_checks": [],
                    })
                );

                let ref_diff = RunReport::for_request(&Request::Diff(Some("HEAD~1..HEAD")));
                assert_eq!(ref_diff.selection, "HEAD~1..HEAD");
                assert_eq!(ref_diff.scope_request, None);

                let all = RunReport::for_request(&Request::AllFunctions);
                assert_eq!(all.selection, "all public functions");
                assert_eq!(all.scope_request, Some(ScopeRequest::AllFunctions));

                let single =
                    RunReport::for_request(&Request::Functions(FunctionSelectors::single(
                        FunctionSelector::try_new("src/a.rs", "alpha").expect("valid"),
                    )));
                assert_eq!(single.selection, "alpha in src/a.rs");
                assert_eq!(
                    single.scope_request,
                    Some(ScopeRequest::Function {
                        file: "src/a.rs".to_owned(),
                        function: "alpha".to_owned(),
                    })
                );

                let mut batch = FunctionSelectors::single(
                    FunctionSelector::try_new("src/b.rs", "beta").expect("valid"),
                );
                assert!(
                    batch.insert(FunctionSelector::try_new("src/a.rs", "alpha").expect("valid"))
                );
                let multi = RunReport::for_request(&Request::Functions(batch));
                assert_eq!(multi.selection, "alpha in src/a.rs, beta in src/b.rs");
                assert_eq!(
                    multi.scope_request,
                    Some(ScopeRequest::Functions {
                        functions: vec![
                            ScopeFunctionRequest {
                                file: "src/a.rs".to_owned(),
                                function: "alpha".to_owned(),
                            },
                            ScopeFunctionRequest {
                                file: "src/b.rs".to_owned(),
                                function: "beta".to_owned(),
                            },
                        ],
                    })
                );
            }
        }

        mod record_incomplete {
            use super::{
                RetainedEvidence, RunOutcome, non_blank, populated_coverage_report,
                populated_fast_report,
            };

            #[test]
            fn marks_incomplete_with_diagnostic_while_retaining_all_evidence_and_metadata() {
                for base in [populated_coverage_report(), populated_fast_report()] {
                    let retained = base.outcome.evidence().expect("completed evidence").clone();
                    let mut actual = base.clone();
                    actual.record_incomplete(non_blank("interrupted"));
                    let mut expected = base;
                    expected.outcome =
                        RunOutcome::incomplete(Some(non_blank("interrupted")), retained)
                            .expect("valid incomplete");
                    assert_eq!(actual, expected);

                    let mut from_incomplete = actual.clone();
                    from_incomplete.record_incomplete(non_blank("second failure"));
                    expected.outcome = RunOutcome::incomplete(
                        Some(non_blank("second failure")),
                        actual.outcome.evidence().expect("evidence").clone(),
                    )
                    .expect("valid incomplete");
                    assert_eq!(from_incomplete, expected);

                    let mut from_superseded = actual.clone();
                    from_superseded.record_superseded(non_blank("superseded: edit"));
                    from_superseded.record_incomplete(non_blank("fallback"));
                    expected.outcome = RunOutcome::incomplete(
                        Some(non_blank("fallback")),
                        RetainedEvidence::empty(),
                    )
                    .expect("valid incomplete");
                    assert_eq!(from_superseded, expected);
                }
            }
        }

        mod record_superseded {
            use super::{
                RunOutcome, RunReport, non_blank, populated_coverage_report, populated_fast_report,
            };

            #[test]
            fn discards_invalidated_evidence_while_preserving_scope_tree_request_and_events() {
                for base in [populated_coverage_report(), populated_fast_report()] {
                    let mut actual = base.clone();
                    actual.record_superseded(non_blank("superseded: edit"));
                    let expected = RunReport {
                        events: base.events,
                        outcome: RunOutcome::superseded(non_blank("superseded: edit")),
                        scope: base.scope,
                        scope_request: base.scope_request,
                        selection: base.selection,
                        working_tree: base.working_tree,
                    };
                    assert_eq!(actual, expected);
                }
            }
        }

        mod serialize {
            use super::{non_blank, populated_coverage_report, populated_fast_report, sample_tree};
            use serde_json::{Value, json};

            #[test]
            fn serializes_verification_fast_incomplete_and_superseded_wire_shapes() {
                let cov = populated_coverage_report();
                let cov_json = serde_json::to_value(&cov).expect("serialize coverage report");
                assert_eq!(cov_json.get("status"), Some(&json!("passed")));
                assert_eq!(
                    cov_json.get("foundation_checks"),
                    Some(&json!(["cargo check"]))
                );
                assert_eq!(
                    cov_json.get("working_tree"),
                    Some(&json!(sample_tree().as_inner()))
                );
                assert!(cov_json.get("error").is_none());
                assert!(cov_json.get("tests").is_none());
                assert!(cov_json.get("coverage").is_some_and(Value::is_array));
                assert!(cov_json.get("mutants").is_some_and(Value::is_array));
                assert!(cov_json.get("skipped").is_some_and(Value::is_array));
                assert!(
                    cov_json
                        .get("zero_mutant_functions")
                        .is_some_and(Value::is_array)
                );

                let one: usize = 1;
                let fast = populated_fast_report();
                let fast_json = serde_json::to_value(&fast).expect("serialize fast report");
                assert_eq!(fast_json.get("status"), Some(&json!("passed")));
                assert_eq!(fast_json.get("foundation_checks"), Some(&json!([])));
                assert_eq!(fast_json.get("mutants"), Some(&json!([])));
                assert!(fast_json.get("coverage").is_none());
                assert!(fast_json.get("skipped").is_none());
                assert!(fast_json.get("zero_mutant_functions").is_none());
                assert_eq!(
                    fast_json.get("tests"),
                    Some(&json!({
                        "failures": [],
                        "missing": [],
                        "passed": true,
                        "property_tests": one,
                        "unit_tests": one,
                    }))
                );

                let mut superseded = cov;
                superseded.record_superseded(non_blank("superseded: newer edit"));
                let sup_json = serde_json::to_value(&superseded).expect("serialize superseded");
                assert_eq!(sup_json.get("status"), Some(&json!("superseded")));
                assert_eq!(
                    sup_json.get("error"),
                    Some(&json!("superseded: newer edit"))
                );
                assert_eq!(sup_json.get("foundation_checks"), Some(&json!([])));
                assert_eq!(sup_json.get("mutants"), Some(&json!([])));
                assert!(sup_json.get("coverage").is_none());
                assert!(sup_json.get("skipped").is_none());
                assert!(sup_json.get("tests").is_none());
                assert!(sup_json.get("zero_mutant_functions").is_none());
            }
        }

        mod withdraw_unattested {
            use super::{
                RetainedEvidence, RunEvidence, RunOutcome, RunReport, VerificationEvidence,
                non_blank, populated_coverage_report, populated_fast_report,
            };

            #[test]
            fn clears_mutants_foundation_and_tests_across_completed_incomplete_and_superseded() {
                let mut completed_cov = populated_coverage_report();
                let base_cov_ev = completed_cov
                    .outcome
                    .evidence()
                    .expect("cov evidence")
                    .clone();
                let base_verif = match base_cov_ev.detail {
                    RunEvidence::Verification(verif) => Some(verif),
                    RunEvidence::FastTests(_) => None,
                }
                .expect("expected verification evidence");
                completed_cov.withdraw_unattested();
                let expected_cov_withdrawn = RetainedEvidence {
                    detail: RunEvidence::Verification(VerificationEvidence {
                        coverage: base_verif.coverage,
                        mutants: Vec::new(),
                        zero_mutant_functions: base_verif.zero_mutant_functions,
                    }),
                    foundation_checks: Vec::new(),
                    skipped: base_cov_ev.skipped,
                };
                assert_eq!(
                    completed_cov.outcome,
                    RunOutcome::incomplete(None, expected_cov_withdrawn.clone())
                        .expect("valid incomplete")
                );

                let mut incomplete_cov = populated_coverage_report();
                incomplete_cov.record_incomplete(non_blank("prior cause"));
                incomplete_cov.withdraw_unattested();
                assert_eq!(
                    incomplete_cov.outcome,
                    RunOutcome::incomplete(Some(non_blank("prior cause")), expected_cov_withdrawn)
                        .expect("valid incomplete")
                );

                let mut completed_fast = populated_fast_report();
                completed_fast.withdraw_unattested();
                assert_eq!(
                    completed_fast.outcome,
                    RunOutcome::incomplete(None, RetainedEvidence::empty())
                        .expect("valid incomplete")
                );

                let mut superseded = populated_coverage_report();
                superseded.record_superseded(non_blank("superseded: edit"));
                let expected_superseded = RunReport {
                    events: superseded.events.clone(),
                    outcome: RunOutcome::superseded(non_blank("superseded: edit")),
                    scope: superseded.scope.clone(),
                    scope_request: superseded.scope_request.clone(),
                    selection: superseded.selection.clone(),
                    working_tree: superseded.working_tree.clone(),
                };
                superseded.withdraw_unattested();
                assert_eq!(superseded, expected_superseded);
            }
        }
    }

    mod skip_reason {
        use super::super::{SkipReason, SkippedFile};
        use crate::workspace::NonProductionReason;

        const ALL: [(SkipReason, &str); 5] = [
            (SkipReason::AuxiliaryNonRustFile, "auxiliary non-Rust file"),
            (
                SkipReason::NonProduction(NonProductionReason::IneligibleCargoTarget),
                "ineligible Cargo target",
            ),
            (
                SkipReason::NonProduction(NonProductionReason::NonProductionCargoTarget),
                "non-production Cargo target",
            ),
            (
                SkipReason::NonProduction(NonProductionReason::NonWorkspaceCargoPackage),
                "non-workspace Cargo package",
            ),
            (
                SkipReason::NonWorkspaceCargoManifest,
                "non-workspace Cargo manifest",
            ),
        ];

        mod as_str {
            use super::ALL;

            #[test]
            fn returns_exact_stable_label_for_every_variant() {
                for (reason, expected) in ALL {
                    assert_eq!(reason.as_str(), expected);
                }
            }
        }

        mod display {
            mod fmt {
                use super::super::ALL;

                #[test]
                fn formats_each_variant_with_its_stable_label() {
                    for (reason, expected) in ALL {
                        assert_eq!(reason.to_string(), expected);
                    }
                }
            }
        }

        mod serialize {
            #![expect(
                clippy::expect_used,
                reason = "JSON serialization of SkipReason and SkippedFile is infallible"
            )]
            use super::{ALL, SkippedFile};
            use serde_json::json;
            use std::path::PathBuf;

            #[test]
            fn serializes_each_variant_and_skipped_file_with_exact_wire_keys() {
                for (reason, expected) in ALL {
                    assert_eq!(
                        serde_json::to_value(reason).expect("serialize SkipReason"),
                        json!(expected)
                    );
                    let file = SkippedFile {
                        path: PathBuf::from("docs/notes.md"),
                        reason,
                    };
                    assert_eq!(
                        serde_json::to_value(&file).expect("serialize SkippedFile"),
                        json!({"path": "docs/notes.md", "reason": expected})
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod mutant_report {
        #![expect(
            clippy::expect_used,
            reason = "generated identifiers and non-zero locations are valid and JSON serialization is infallible"
        )]
        use super::super::{MutantReport, SourceLocation};
        use crate::mutation::MutantId;
        use crate::selection::FunctionIdentity;
        use crate::workspace::SourcePath;
        use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};
        use core::num::NonZeroUsize;
        use proptest::prelude::*;
        use proptest::test_runner::{Config, FileFailurePersistence};
        use serde_json::json;

        fn config() -> Config {
            Config {
                cases: 24,
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                    "proptest-regressions/lib.txt",
                ))),
                ..Config::default()
            }
        }

        fn sample_row(
            id: &str,
            evidence: CheckEvidence,
            location: Option<SourceLocation>,
        ) -> MutantReport {
            MutantReport {
                detail: json!("witness"),
                evidence,
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                function: FunctionIdentity::try_new("pkg::check".to_owned()).expect("valid fn"),
                id: MutantId::try_new(id.to_owned()).expect("valid id"),
                location,
                original: ">".to_owned(),
                replacement: ">=".to_owned(),
            }
        }

        mod closed {
            use super::{
                CheckEvidence, PropertyOutcome, UnitOutcome, any, config, prop_assert_eq, proptest,
                sample_row,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn matches_evidence_closed_across_all_variants(
                    id in "[a-z][a-z0-9-]{0,8}",
                    unit in any::<UnitOutcome>(),
                    property in any::<PropertyOutcome>(),
                ) {
                    for evidence in [
                        CheckEvidence::EquivalentByLint,
                        CheckEvidence::Open,
                        CheckEvidence::Proof,
                        CheckEvidence::Structure,
                        CheckEvidence::Suites(unit, property),
                    ] {
                        prop_assert_eq!(
                            sample_row(&id, evidence, None).closed(),
                            evidence.closed()
                        );
                    }
                }
            }
        }

        mod outcome {
            use super::{
                CheckEvidence, PropertyOutcome, UnitOutcome, any, config, prop_assert_eq, proptest,
                sample_row,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn matches_evidence_outcome_across_all_variants(
                    id in "[a-z][a-z0-9-]{0,8}",
                    unit in any::<UnitOutcome>(),
                    property in any::<PropertyOutcome>(),
                ) {
                    for evidence in [
                        CheckEvidence::EquivalentByLint,
                        CheckEvidence::Open,
                        CheckEvidence::Proof,
                        CheckEvidence::Structure,
                        CheckEvidence::Suites(unit, property),
                    ] {
                        prop_assert_eq!(
                            sample_row(&id, evidence, None).outcome(),
                            evidence.report_labels().0
                        );
                    }
                }
            }
        }

        mod serialize {
            use super::{
                CheckEvidence, NonZeroUsize, PropertyOutcome, SourceLocation, UnitOutcome, any,
                config, json, prop_assert_eq, proptest, sample_row,
            };

            const ONE: usize = 1;
            const MAX_LINE: usize = 500;
            const MAX_COLUMN: usize = 120;

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn emits_consistent_derived_fields_and_optional_location(
                    id in "[a-z][a-z0-9-]{0,8}",
                    line in ONE..MAX_LINE,
                    column in ONE..MAX_COLUMN,
                    has_loc in any::<bool>(),
                    unit in any::<UnitOutcome>(),
                    property in any::<PropertyOutcome>(),
                ) {
                    let location = has_loc.then(|| SourceLocation {
                        column: NonZeroUsize::new(column).expect("column >= 1"),
                        line: NonZeroUsize::new(line).expect("line >= 1"),
                    });
                    let evidence = CheckEvidence::Suites(unit, property);
                    let row = sample_row(&id, evidence, location);
                    let mut expected = json!({
                        "id": id,
                        "file": "src/lib.rs",
                        "function": "pkg::check",
                        "original": ">",
                        "replacement": ">=",
                        "outcome": "suites",
                        "unit": unit,
                        "property": property,
                        "closed": evidence.closed(),
                        "evidence": evidence,
                        "detail": "witness",
                    });
                    if has_loc {
                        let obj = expected.as_object_mut().expect("object");
                        drop(obj.insert("line".to_owned(), json!(line)));
                        drop(obj.insert("column".to_owned(), json!(column)));
                    }
                    prop_assert_eq!(
                        serde_json::to_value(&row).expect("serialize suite row"),
                        expected
                    );

                    let proof_row = sample_row(&id, CheckEvidence::Proof, None);
                    prop_assert_eq!(
                        serde_json::to_value(&proof_row).expect("serialize proof row"),
                        json!({
                            "id": id,
                            "file": "src/lib.rs",
                            "function": "pkg::check",
                            "original": ">",
                            "replacement": ">=",
                            "outcome": "proof",
                            "closed": true,
                            "evidence": "proof",
                            "detail": "witness",
                        })
                    );
                }
            }
        }
    }

    mod scope_request {
        mod from_request {
            #![expect(
                clippy::expect_used,
                reason = "generated selectors are valid and JSON serialization is infallible"
            )]
            use super::super::super::{ScopeFunctionRequest, ScopeRequest};
            use crate::driver::{FunctionSelector, FunctionSelectors, Request};
            use proptest::prelude::*;
            use proptest::test_runner::{Config, FileFailurePersistence};
            use serde_json::json;

            fn config() -> Config {
                Config {
                    cases: 24,
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                        "proptest-regressions/lib.txt",
                    ))),
                    ..Config::default()
                }
            }

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn preserves_diff_none_all_single_and_sorted_multi_requests(
                    reference in "[a-zA-Z0-9]{1,8}",
                    first in "fn_[a-z]{1,6}",
                    second in "fn_[a-z]{1,6}",
                ) {
                    prop_assert_eq!(ScopeRequest::from_request(&Request::Diff(None)), None);
                    prop_assert_eq!(
                        ScopeRequest::from_request(&Request::Diff(Some(&reference))),
                        None
                    );

                    let all = ScopeRequest::from_request(&Request::AllFunctions)
                        .expect("all-functions");
                    prop_assert_eq!(
                        serde_json::to_value(&all).expect("serialize all"),
                        json!({"kind": "all-functions"})
                    );

                    let single = ScopeRequest::from_request(&Request::Functions(
                        FunctionSelectors::single(
                            FunctionSelector::try_new("src/lib.rs", &first).expect("valid"),
                        ),
                    ))
                    .expect("single");
                    prop_assert_eq!(
                        serde_json::to_value(&single).expect("serialize single"),
                        json!({"kind": "function", "file": "src/lib.rs", "function": first})
                    );

                    let mut batch = FunctionSelectors::single(
                        FunctionSelector::try_new("src/b.rs", &second).expect("valid"),
                    );
                    prop_assert!(
                        batch.insert(
                            FunctionSelector::try_new("src/a.rs", &first).expect("valid"),
                        )
                    );
                    let multi = ScopeRequest::from_request(&Request::Functions(batch))
                        .expect("multi");
                    prop_assert_eq!(
                        &multi,
                        &ScopeRequest::Functions {
                            functions: vec![
                                ScopeFunctionRequest {
                                    file: "src/a.rs".to_owned(),
                                    function: first.clone(),
                                },
                                ScopeFunctionRequest {
                                    file: "src/b.rs".to_owned(),
                                    function: second.clone(),
                                },
                            ],
                        }
                    );
                    prop_assert_eq!(
                        serde_json::to_value(&multi).expect("serialize multi"),
                        json!({
                            "kind": "functions",
                            "functions": [
                                {"file": "src/a.rs", "function": first},
                                {"file": "src/b.rs", "function": second},
                            ],
                        })
                    );
                }
            }
        }
    }

    mod zero_mutant_function {
        mod no_viable_sites {
            #![expect(
                clippy::expect_used,
                reason = "generated identifiers are valid and JSON serialization is infallible"
            )]
            use super::super::super::{ZeroMutantFunction, ZeroMutantReason};
            use crate::selection::FunctionIdentity;
            use crate::workspace::SourcePath;
            use proptest::prelude::*;
            use proptest::test_runner::{Config, FileFailurePersistence};
            use serde_json::json;

            fn config() -> Config {
                Config {
                    cases: 24,
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                        "proptest-regressions/lib.txt",
                    ))),
                    ..Config::default()
                }
            }

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn serializes_generated_function_and_file_with_closed_reason(
                    file in "src/[a-z]{1,6}\\.rs",
                    func in "fn_[a-z]{1,6}",
                ) {
                    let entry = ZeroMutantFunction::no_viable_sites(
                        SourcePath::try_new(file.clone()).expect("valid path"),
                        FunctionIdentity::try_new(func.clone()).expect("valid fn"),
                    );
                    prop_assert_eq!(entry.reason, ZeroMutantReason::NoViableMutationSites);
                    prop_assert_eq!(
                        serde_json::to_value(&entry).expect("serialize zero mutant"),
                        json!({
                            "file": file,
                            "function": func,
                            "reason": "no viable mutation sites",
                        })
                    );
                }
            }
        }
    }

    mod retained_evidence {
        mod empty {
            use super::super::super::{RetainedEvidence, RunEvidence, VerificationEvidence};
            use proptest::prelude::*;
            use proptest::test_runner::{Config, FileFailurePersistence};

            fn config() -> Config {
                Config {
                    cases: 16,
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                        "proptest-regressions/lib.txt",
                    ))),
                    ..Config::default()
                }
            }

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn always_constructs_identical_empty_verification_container(_seed in any::<u8>()) {
                    let empty = RetainedEvidence::empty();
                    prop_assert_eq!(
                        empty,
                        RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: Vec::new(),
                                zero_mutant_functions: Vec::new(),
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        }
                    );
                }
            }
        }
    }

    mod run_outcome {
        #![expect(
            clippy::expect_used,
            reason = "generated identifiers and non-blank diagnostics are valid"
        )]
        use super::super::{
            MutantReport, RetainedEvidence, RunEvidence, RunOutcome, RunOutcomeError, SkipReason,
            SkippedFile, VerificationEvidence, ZeroMutantFunction,
        };
        use crate::coverage::{
            AxisCoverage, CombinedCoverage, CoverageDetail, CoverageRow, FunctionHit, LineSpan,
            Metrics, SuiteCoverage, TestsReport,
        };
        use crate::mutation::MutantId;
        use crate::selection::{FunctionIdentity, TestName};
        use crate::workspace::{PackageName, SourcePath, TargetName};
        use crate::{CheckEvidence, NonBlankText, PropertyOutcome, Status, UnitOutcome};
        use proptest::prelude::*;
        use proptest::test_runner::{Config, FileFailurePersistence};
        use serde_json::json;
        use std::path::PathBuf;

        fn config() -> Config {
            Config {
                cases: 24,
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                    "proptest-regressions/lib.txt",
                ))),
                ..Config::default()
            }
        }

        fn complete_metrics() -> Metrics {
            Metrics {
                branches: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                function: FunctionHit::Hit,
                lines: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                regions: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
            }
        }

        fn coverage_row(passed: bool) -> CoverageRow {
            let suite = |suite_mod: &str| {
                if passed {
                    SuiteCoverage::Measured {
                        metrics: complete_metrics(),
                        tests_run: vec![
                            TestName::try_new(format!("{suite_mod}::f::ok")).expect("valid"),
                        ],
                    }
                } else {
                    SuiteCoverage::NoMatchingTests
                }
            };
            CoverageRow {
                detail: CoverageDetail::Public {
                    combined: if passed {
                        CombinedCoverage::Measured(complete_metrics())
                    } else {
                        CombinedCoverage::NoMatchingTests
                    },
                    property: suite("proptests"),
                    unit: suite("tests"),
                },
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                function: FunctionIdentity::try_new("pkg::f".to_owned()).expect("valid fn"),
                package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                span_lines: LineSpan::try_new(1, 3).expect("valid span"),
                target: TargetName::try_new("pkg".to_owned()).expect("valid target"),
            }
        }

        fn mutant_row(closed: bool) -> MutantReport {
            MutantReport {
                detail: json!("witness"),
                evidence: if closed {
                    CheckEvidence::Proof
                } else {
                    CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived)
                },
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                function: FunctionIdentity::try_new("pkg::f".to_owned()).expect("valid fn"),
                id: MutantId::try_new("m-1".to_owned()).expect("valid id"),
                location: None,
                original: ">".to_owned(),
                replacement: ">=".to_owned(),
            }
        }

        fn non_blank(text: &str) -> NonBlankText {
            NonBlankText::try_new(text.to_owned()).expect("non-blank")
        }

        mod completed {
            use super::{
                FunctionIdentity, MutantId, PathBuf, RetainedEvidence, RunEvidence, RunOutcome,
                RunOutcomeError, SkipReason, SkippedFile, SourcePath, Status, TestsReport,
                VerificationEvidence, ZeroMutantFunction, any, config, coverage_row, mutant_row,
                non_blank, prop_assert_eq, proptest,
            };

            const MAX_TESTS: usize = 4;

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn classifies_all_verification_combinations_and_fast_test_combinations(
                    has_cov in any::<bool>(),
                    cov_ok in any::<bool>(),
                    has_mutant in any::<bool>(),
                    mutant_ok in any::<bool>(),
                    has_zero in any::<bool>(),
                    has_foundation in any::<bool>(),
                    has_skipped in any::<bool>(),
                    unit_tests in 0..MAX_TESTS,
                    property_tests in 0..MAX_TESTS,
                    has_missing in any::<bool>(),
                ) {
                    let combos = [
                        (false, false, false, false, false),
                        (true, false, false, false, false),
                        (false, true, false, false, false),
                        (false, false, true, false, false),
                        (false, false, false, true, false),
                        (false, false, false, false, true),
                        (has_cov, has_mutant, has_zero, has_foundation, has_skipped),
                    ];
                    for (use_cov, use_mutant, use_zero, use_foundation, use_skipped) in combos {
                        let verification = VerificationEvidence {
                            coverage: use_cov.then(|| vec![coverage_row(cov_ok)]),
                            mutants: if use_mutant {
                                vec![mutant_row(mutant_ok)]
                            } else {
                                Vec::new()
                            },
                            zero_mutant_functions: if use_zero {
                                vec![ZeroMutantFunction::no_viable_sites(
                                    SourcePath::try_new("src/lib.rs".to_owned()).expect("valid"),
                                    FunctionIdentity::try_new("pkg::noop".to_owned())
                                        .expect("valid"),
                                )]
                            } else {
                                Vec::new()
                            },
                        };
                        let evidence = RetainedEvidence {
                            detail: RunEvidence::Verification(verification),
                            foundation_checks: if use_foundation {
                                vec![non_blank("cargo check")]
                            } else {
                                Vec::new()
                            },
                            skipped: if use_skipped {
                                vec![SkippedFile {
                                    path: PathBuf::from("README.md"),
                                    reason: SkipReason::AuxiliaryNonRustFile,
                                }]
                            } else {
                                Vec::new()
                            },
                        };
                        let has_any =
                            use_cov || use_mutant || use_zero || use_foundation || use_skipped;
                        let has_open = (use_cov && !cov_ok) || (use_mutant && !mutant_ok);
                        let actual = RunOutcome::completed(evidence.clone());
                        if has_any {
                            let outcome = actual.expect("non-empty verification outcome");
                            let expected_status = if has_open {
                                Status::Survived
                            } else {
                                Status::Passed
                            };
                            prop_assert_eq!(outcome.status(), expected_status);
                            prop_assert_eq!(outcome.error(), None);
                            prop_assert_eq!(outcome.evidence(), Some(&evidence));
                        } else {
                            prop_assert_eq!(actual, Err(RunOutcomeError::EmptyCompletedEvidence));
                        }
                    }

                    for (unit_count, prop_count, missing_flag) in [
                        (0, 0, false),
                        (0, 1, false),
                        (1, 0, false),
                        (1, 1, false),
                        (unit_tests, property_tests, has_missing),
                    ] {
                        let fast_evidence = RetainedEvidence {
                            detail: RunEvidence::FastTests(TestsReport {
                                failures: Vec::new(),
                                missing: if missing_flag {
                                    vec!["missing suite".to_owned()]
                                } else {
                                    Vec::new()
                                },
                                property_tests: prop_count,
                                unit_tests: unit_count,
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        };
                        let fast_actual = RunOutcome::completed(fast_evidence.clone());
                        if missing_flag {
                            let outcome = fast_actual.expect("failing fast tests");
                            prop_assert_eq!(outcome.status(), Status::Failed);
                            prop_assert_eq!(outcome.error(), None);
                            prop_assert_eq!(outcome.evidence(), Some(&fast_evidence));
                        } else if unit_count == 0 || prop_count == 0 {
                            prop_assert_eq!(
                                fast_actual,
                                Err(RunOutcomeError::PassingTestsMissingSuiteCounts)
                            );
                        } else {
                            let outcome = fast_actual.expect("passing fast tests");
                            prop_assert_eq!(outcome.status(), Status::Passed);
                            prop_assert_eq!(outcome.error(), None);
                            prop_assert_eq!(outcome.evidence(), Some(&fast_evidence));
                        }
                    }
                }

                #[test]
                fn rejects_generated_duplicate_mutants_and_overlapping_zero_mutant_functions(
                    id_stem in "[a-z][a-z0-9-]{0,8}",
                    fn_stem in "[a-z][a-z0-9_]{0,8}",
                    closed in any::<bool>(),
                ) {
                    let mut row = mutant_row(closed);
                    row.id = MutantId::try_new(id_stem).expect("id");
                    row.function =
                        FunctionIdentity::try_new(format!("pkg::{fn_stem}")).expect("fn");
                    let dup = RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: None,
                            mutants: vec![row.clone(), row.clone()],
                            zero_mutant_functions: Vec::new(),
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    };
                    prop_assert_eq!(
                        RunOutcome::completed(dup),
                        Err(RunOutcomeError::DuplicateMutantId { id: row.id.clone() })
                    );

                    let overlap = RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: None,
                            mutants: vec![row.clone()],
                            zero_mutant_functions: vec![ZeroMutantFunction::no_viable_sites(
                                row.file.clone(),
                                row.function.clone(),
                            )],
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    };
                    prop_assert_eq!(
                        RunOutcome::completed(overlap),
                        Err(RunOutcomeError::OverlappingMutantAndZeroMutantFunction {
                            file: row.file.clone(),
                            function: row.function.clone(),
                        })
                    );

                    let numeric: i32 = 42;
                    let mut bad_witness = row.clone();
                    bad_witness.detail = serde_json::json!(numeric);
                    prop_assert_eq!(
                        RunOutcome::completed(RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: vec![bad_witness],
                                zero_mutant_functions: Vec::new(),
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        }),
                        Err(RunOutcomeError::InvalidMutantWitness { id: row.id.clone() })
                    );

                    let mut blank_file = row.clone();
                    blank_file.file = SourcePath::try_new(" ".to_owned()).expect("space");
                    prop_assert_eq!(
                        RunOutcome::completed(RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: vec![blank_file],
                                zero_mutant_functions: Vec::new(),
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        }),
                        Err(RunOutcomeError::BlankFilePath)
                    );
                    prop_assert_eq!(
                        RunOutcome::completed(RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: Vec::new(),
                                zero_mutant_functions: vec![ZeroMutantFunction::no_viable_sites(
                                    SourcePath::try_new(" ".to_owned()).expect("space"),
                                    row.function.clone(),
                                )],
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        }),
                        Err(RunOutcomeError::BlankFilePath)
                    );
                    prop_assert_eq!(
                        RunOutcome::completed(RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence::default()),
                            foundation_checks: Vec::new(),
                            skipped: vec![SkippedFile {
                                path: PathBuf::from(" "),
                                reason: SkipReason::AuxiliaryNonRustFile,
                            }],
                        }),
                        Err(RunOutcomeError::BlankSkippedPath)
                    );
                    prop_assert_eq!(
                        RunOutcome::completed(RetainedEvidence {
                            detail: RunEvidence::FastTests(TestsReport {
                                failures: Vec::new(),
                                missing: vec![" ".to_owned()],
                                property_tests: 1,
                                unit_tests: 1,
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        }),
                        Err(RunOutcomeError::BlankTestsMissingEntry)
                    );

                    let other_file = SourcePath::try_new("src/other.rs".to_owned()).expect("path");
                    let other_fn = FunctionIdentity::try_new(format!("pkg::{fn_stem}_other"))
                        .expect("other fn");
                    let disjoint = RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: None,
                            mutants: vec![row.clone()],
                            zero_mutant_functions: vec![
                                ZeroMutantFunction::no_viable_sites(row.file, other_fn),
                                ZeroMutantFunction::no_viable_sites(other_file, row.function),
                            ],
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    };
                    let ok_disjoint = RunOutcome::completed(disjoint).expect("disjoint valid");
                    prop_assert_eq!(
                        ok_disjoint.status(),
                        if closed {
                            Status::Passed
                        } else {
                            Status::Survived
                        }
                    );
                }
            }
        }

        mod error {
            use super::{
                RetainedEvidence, RunOutcome, config, non_blank, prop_assert_eq, proptest,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn returns_none_when_completed_or_undiagnosed_and_some_when_diagnosed_or_superseded(
                    diagnostic in "[a-z][a-z0-9 ]{0,20}",
                ) {
                    let completed = RunOutcome::completed(RetainedEvidence {
                        foundation_checks: vec![non_blank("cargo check")],
                        ..RetainedEvidence::empty()
                    })
                    .expect("completed");
                    let undiagnosed =
                        RunOutcome::incomplete(None, RetainedEvidence::empty()).expect("empty");
                    let diagnosed = RunOutcome::incomplete(
                        Some(non_blank(&diagnostic)),
                        RetainedEvidence::empty(),
                    )
                    .expect("diagnosed");
                    let superseded = RunOutcome::superseded(non_blank(&diagnostic));
                    prop_assert_eq!(completed.error(), None);
                    prop_assert_eq!(undiagnosed.error(), None);
                    prop_assert_eq!(diagnosed.error(), Some(diagnostic.as_str()));
                    prop_assert_eq!(superseded.error(), Some(diagnostic.as_str()));
                }
            }
        }

        mod evidence {
            use super::{
                RetainedEvidence, RunOutcome, config, non_blank, prop_assert_eq, proptest,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn returns_some_for_completed_and_incomplete_and_none_for_superseded(
                    check in "[a-z][a-z0-9_-]{0,12}",
                    diagnostic in "[a-z][a-z0-9 ]{0,16}",
                ) {
                    let retained = RetainedEvidence {
                        foundation_checks: vec![non_blank(&check)],
                        ..RetainedEvidence::empty()
                    };
                    let completed = RunOutcome::completed(retained.clone()).expect("completed");
                    let incomplete =
                        RunOutcome::incomplete(Some(non_blank(&diagnostic)), retained.clone())
                            .expect("incomplete");
                    let superseded = RunOutcome::superseded(non_blank(&diagnostic));
                    prop_assert_eq!(completed.evidence(), Some(&retained));
                    prop_assert_eq!(incomplete.evidence(), Some(&retained));
                    prop_assert_eq!(superseded.evidence(), None);
                }
            }
        }

        mod incomplete {
            use super::{
                FunctionIdentity, MutantId, PathBuf, RetainedEvidence, RunEvidence, RunOutcome,
                RunOutcomeError, SkipReason, SkippedFile, SourcePath, Status, TestsReport,
                VerificationEvidence, ZeroMutantFunction, any, config, mutant_row, non_blank,
                prop_assert_eq, proptest,
            };

            const MAX_TESTS: usize = 4;

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn validates_optional_diagnostic_fast_test_counts_and_verification_invariants(
                    has_error in any::<bool>(),
                    diagnostic in "[a-z][a-z0-9 ]{0,16}",
                    unit_tests in 0..MAX_TESTS,
                    property_tests in 0..MAX_TESTS,
                    has_missing in any::<bool>(),
                    id_stem in "[a-z][a-z0-9-]{0,8}",
                    fn_stem in "[a-z][a-z0-9_]{0,8}",
                ) {
                    let error = has_error.then(|| non_blank(&diagnostic));
                    let retained = RetainedEvidence::empty();
                    let outcome = RunOutcome::incomplete(error.clone(), retained.clone())
                        .expect("empty incomplete");
                    prop_assert_eq!(outcome.status(), Status::Incomplete);
                    prop_assert_eq!(
                        outcome.error(),
                        has_error.then_some(diagnostic.as_str())
                    );
                    prop_assert_eq!(outcome.evidence(), Some(&retained));

                    for (unit_count, prop_count, missing_flag) in [
                        (0, 0, false),
                        (0, 1, false),
                        (1, 0, false),
                        (1, 1, false),
                        (unit_tests, property_tests, has_missing),
                    ] {
                        let fast_evidence = RetainedEvidence {
                            detail: RunEvidence::FastTests(TestsReport {
                                failures: Vec::new(),
                                missing: if missing_flag {
                                    vec!["missing".to_owned()]
                                } else {
                                    Vec::new()
                                },
                                property_tests: prop_count,
                                unit_tests: unit_count,
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        };
                        let fast_actual =
                            RunOutcome::incomplete(error.clone(), fast_evidence.clone());
                        if !missing_flag && (unit_count == 0 || prop_count == 0) {
                            prop_assert_eq!(
                                fast_actual,
                                Err(RunOutcomeError::PassingTestsMissingSuiteCounts)
                            );
                        } else {
                            let valid = fast_actual.expect("valid incomplete fast tests");
                            prop_assert_eq!(valid.status(), Status::Incomplete);
                            prop_assert_eq!(valid.evidence(), Some(&fast_evidence));
                        }
                    }

                    let mut row = mutant_row(true);
                    row.id = MutantId::try_new(id_stem).expect("id");
                    row.function =
                        FunctionIdentity::try_new(format!("pkg::{fn_stem}")).expect("fn");
                    prop_assert_eq!(
                        RunOutcome::incomplete(
                            error.clone(),
                            RetainedEvidence {
                                detail: RunEvidence::Verification(VerificationEvidence {
                                    coverage: None,
                                    mutants: vec![row.clone(), row.clone()],
                                    zero_mutant_functions: Vec::new(),
                                }),
                                foundation_checks: Vec::new(),
                                skipped: Vec::new(),
                            },
                        ),
                        Err(RunOutcomeError::DuplicateMutantId { id: row.id.clone() })
                    );
                    prop_assert_eq!(
                        RunOutcome::incomplete(
                            error.clone(),
                            RetainedEvidence {
                                detail: RunEvidence::Verification(VerificationEvidence {
                                    coverage: None,
                                    mutants: vec![row.clone()],
                                    zero_mutant_functions: vec![ZeroMutantFunction::no_viable_sites(
                                        row.file.clone(),
                                        row.function.clone(),
                                    )],
                                }),
                                foundation_checks: Vec::new(),
                                skipped: Vec::new(),
                            },
                        ),
                        Err(RunOutcomeError::OverlappingMutantAndZeroMutantFunction {
                            file: row.file.clone(),
                            function: row.function.clone(),
                        })
                    );
                    let other_file = SourcePath::try_new("src/other.rs".to_owned()).expect("path");
                    let other_fn = FunctionIdentity::try_new(format!("pkg::{fn_stem}_other"))
                        .expect("other fn");
                    let disjoint = RunOutcome::incomplete(
                        error.clone(),
                        RetainedEvidence {
                            detail: RunEvidence::Verification(VerificationEvidence {
                                coverage: None,
                                mutants: vec![row.clone()],
                                zero_mutant_functions: vec![
                                    ZeroMutantFunction::no_viable_sites(row.file, other_fn),
                                    ZeroMutantFunction::no_viable_sites(other_file, row.function),
                                ],
                            }),
                            foundation_checks: Vec::new(),
                            skipped: Vec::new(),
                        },
                    )
                    .expect("disjoint incomplete valid");
                    prop_assert_eq!(disjoint.status(), Status::Incomplete);

                    let numeric: i32 = 42;
                    let mut bad_witness = mutant_row(true);
                    bad_witness.id = row.id.clone();
                    bad_witness.detail = serde_json::json!(numeric);
                    prop_assert_eq!(
                        RunOutcome::incomplete(
                            error.clone(),
                            RetainedEvidence {
                                detail: RunEvidence::Verification(VerificationEvidence {
                                    coverage: None,
                                    mutants: vec![bad_witness],
                                    zero_mutant_functions: Vec::new(),
                                }),
                                foundation_checks: Vec::new(),
                                skipped: Vec::new(),
                            },
                        ),
                        Err(RunOutcomeError::InvalidMutantWitness { id: row.id })
                    );
                    let mut blank_file = mutant_row(true);
                    blank_file.file = SourcePath::try_new(" ".to_owned()).expect("space");
                    prop_assert_eq!(
                        RunOutcome::incomplete(
                            error.clone(),
                            RetainedEvidence {
                                detail: RunEvidence::Verification(VerificationEvidence {
                                    coverage: None,
                                    mutants: vec![blank_file],
                                    zero_mutant_functions: Vec::new(),
                                }),
                                foundation_checks: Vec::new(),
                                skipped: Vec::new(),
                            },
                        ),
                        Err(RunOutcomeError::BlankFilePath)
                    );
                    prop_assert_eq!(
                        RunOutcome::incomplete(
                            error.clone(),
                            RetainedEvidence {
                                detail: RunEvidence::Verification(VerificationEvidence::default()),
                                foundation_checks: Vec::new(),
                                skipped: vec![SkippedFile {
                                    path: PathBuf::from(" "),
                                    reason: SkipReason::AuxiliaryNonRustFile,
                                }],
                            },
                        ),
                        Err(RunOutcomeError::BlankSkippedPath)
                    );
                    prop_assert_eq!(
                        RunOutcome::incomplete(
                            error,
                            RetainedEvidence {
                                detail: RunEvidence::FastTests(TestsReport {
                                    failures: Vec::new(),
                                    missing: vec![" ".to_owned()],
                                    property_tests: 1,
                                    unit_tests: 1,
                                }),
                                foundation_checks: Vec::new(),
                                skipped: Vec::new(),
                            },
                        ),
                        Err(RunOutcomeError::BlankTestsMissingEntry)
                    );
                }
            }
        }

        mod status {
            use super::{
                RetainedEvidence, RunEvidence, RunOutcome, Status, TestsReport,
                VerificationEvidence, config, mutant_row, non_blank, prop_assert_eq, proptest,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn maps_every_outcome_variant_to_its_closed_status(
                    diagnostic in "[a-z][a-z0-9 ]{0,16}",
                ) {
                    let passed = RunOutcome::completed(RetainedEvidence {
                        foundation_checks: vec![non_blank("cargo check")],
                        ..RetainedEvidence::empty()
                    })
                    .expect("passed");
                    let survived = RunOutcome::completed(RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: None,
                            mutants: vec![mutant_row(false)],
                            zero_mutant_functions: Vec::new(),
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    })
                    .expect("survived");
                    let failed = RunOutcome::completed(RetainedEvidence {
                        detail: RunEvidence::FastTests(TestsReport {
                            failures: Vec::new(),
                            missing: vec!["missing".to_owned()],
                            property_tests: 0,
                            unit_tests: 0,
                        }),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    })
                    .expect("failed");
                    let incomplete = RunOutcome::incomplete(
                        Some(non_blank(&diagnostic)),
                        RetainedEvidence::empty(),
                    )
                    .expect("incomplete");
                    let superseded = RunOutcome::superseded(non_blank(&diagnostic));

                    prop_assert_eq!(passed.status(), Status::Passed);
                    prop_assert_eq!(survived.status(), Status::Survived);
                    prop_assert_eq!(failed.status(), Status::Failed);
                    prop_assert_eq!(incomplete.status(), Status::Incomplete);
                    prop_assert_eq!(superseded.status(), Status::Superseded);
                }
            }
        }

        mod superseded {
            use super::{RunOutcome, Status, config, non_blank, prop_assert_eq, proptest};

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn always_records_superseded_status_with_diagnostic_and_no_evidence(
                    diagnostic in "[a-z][a-z0-9 ]{0,20}",
                ) {
                    let outcome = RunOutcome::superseded(non_blank(&diagnostic));
                    prop_assert_eq!(outcome.status(), Status::Superseded);
                    prop_assert_eq!(outcome.error(), Some(diagnostic.as_str()));
                    prop_assert_eq!(outcome.evidence(), None);
                }
            }
        }
    }

    mod run_report {
        #![expect(
            clippy::expect_used,
            reason = "generated report fixtures are valid and JSON serialization is infallible"
        )]
        use super::super::{
            MutantReport, RetainedEvidence, RunEvidence, RunOutcome, RunReport, ScopeEntry,
            ScopeFunctionRequest, ScopeRequest, SkipReason, SkippedFile, VerificationEvidence,
            ZeroMutantFunction,
        };
        use crate::checkout::GitTreeId;
        use crate::coverage::{
            AxisCoverage, CombinedCoverage, CoverageDetail, CoverageRow, FunctionHit, LineSpan,
            Metrics, SuiteCoverage, TestsReport,
        };
        use crate::driver::{FunctionSelector, FunctionSelectors, Request};
        use crate::mutation::MutantId;
        use crate::selection::{FunctionIdentity, TestName, TestPrefix};
        use crate::workspace::{PackageName, SourcePath, TargetName};
        use crate::{CheckEvidence, NonBlankText, Status};
        use proptest::prelude::*;
        use proptest::test_runner::{Config, FileFailurePersistence};
        use serde_json::json;
        use std::path::PathBuf;

        fn config() -> Config {
            Config {
                cases: 24,
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                    "proptest-regressions/lib.txt",
                ))),
                ..Config::default()
            }
        }

        fn non_blank(text: &str) -> NonBlankText {
            NonBlankText::try_new(text.to_owned()).expect("non-blank")
        }

        fn sample_tree() -> GitTreeId {
            GitTreeId::try_new("0123456789abcdef0123456789abcdef01234567".to_owned())
                .expect("valid git tree id")
        }

        fn complete_metrics() -> Metrics {
            Metrics {
                branches: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                function: FunctionHit::Hit,
                lines: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                regions: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
            }
        }

        fn populated_coverage_report(name: &str) -> RunReport {
            let file = SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path");
            let demo_fn = FunctionIdentity::try_new(name.to_owned()).expect("valid fn");
            let noop_name = format!("{name}_noop");
            let noop_fn = FunctionIdentity::try_new(noop_name.clone()).expect("valid noop fn");
            let package = PackageName::try_new("pkg".to_owned()).expect("valid pkg");
            let target = TargetName::try_new("pkg".to_owned()).expect("valid target");
            let unit_prefix =
                TestPrefix::try_new(format!("tests::{name}::")).expect("valid unit prefix");
            let prop_prefix =
                TestPrefix::try_new(format!("proptests::{name}::")).expect("valid prop prefix");
            let noop_unit =
                TestPrefix::try_new(format!("tests::{noop_name}::")).expect("valid noop unit");
            let noop_prop =
                TestPrefix::try_new(format!("proptests::{noop_name}::")).expect("valid noop prop");
            let unit_test =
                TestName::try_new(format!("tests::{name}::unit_case")).expect("valid unit test");
            let prop_test = TestName::try_new(format!("proptests::{name}::prop_case"))
                .expect("valid prop test");
            let mut report = RunReport::for_request(&Request::Diff(Some(name)));
            report.outcome = RunOutcome::completed(RetainedEvidence {
                detail: RunEvidence::Verification(VerificationEvidence {
                    coverage: Some(vec![CoverageRow {
                        detail: CoverageDetail::Public {
                            combined: CombinedCoverage::Measured(complete_metrics()),
                            property: SuiteCoverage::Measured {
                                metrics: complete_metrics(),
                                tests_run: vec![prop_test],
                            },
                            unit: SuiteCoverage::Measured {
                                metrics: complete_metrics(),
                                tests_run: vec![unit_test],
                            },
                        },
                        file: file.clone(),
                        function: demo_fn.clone(),
                        package: package.clone(),
                        span_lines: LineSpan::try_new(1, 5).expect("valid span"),
                        target: target.clone(),
                    }]),
                    mutants: vec![MutantReport {
                        detail: json!("proof witness"),
                        evidence: CheckEvidence::Proof,
                        file: file.clone(),
                        function: demo_fn.clone(),
                        id: MutantId::try_new("m-1".to_owned()).expect("valid id"),
                        location: None,
                        original: ">".to_owned(),
                        replacement: ">=".to_owned(),
                    }],
                    zero_mutant_functions: vec![ZeroMutantFunction::no_viable_sites(
                        file.clone(),
                        noop_fn.clone(),
                    )],
                }),
                foundation_checks: vec![non_blank("cargo check")],
                skipped: vec![SkippedFile {
                    path: PathBuf::from("README.md"),
                    reason: SkipReason::AuxiliaryNonRustFile,
                }],
            })
            .expect("valid passed");
            report.working_tree = Some(sample_tree());
            report.scope.push(ScopeEntry {
                file: file.clone(),
                function: demo_fn,
                name: name.to_owned(),
                package: package.clone(),
                property_prefixes: vec![prop_prefix],
                target: target.clone(),
                unit_prefixes: vec![unit_prefix],
            });
            report.scope.push(ScopeEntry {
                file,
                function: noop_fn,
                name: noop_name,
                package,
                property_prefixes: vec![noop_prop],
                target,
                unit_prefixes: vec![noop_unit],
            });
            report.events = Some(PathBuf::from("target/rti/run-1/events.jsonl"));
            report
        }

        fn populated_fast_report(name: &str) -> RunReport {
            let file = SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path");
            let function = FunctionIdentity::try_new(name.to_owned()).expect("valid fn");
            let package = PackageName::try_new("pkg".to_owned()).expect("valid pkg");
            let target = TargetName::try_new("pkg".to_owned()).expect("valid target");
            let unit_prefix =
                TestPrefix::try_new(format!("tests::{name}::")).expect("valid unit prefix");
            let prop_prefix =
                TestPrefix::try_new(format!("proptests::{name}::")).expect("valid prop prefix");
            let mut report = RunReport::for_request(&Request::AllFunctions);
            report.outcome = RunOutcome::completed(RetainedEvidence {
                detail: RunEvidence::FastTests(TestsReport {
                    failures: Vec::new(),
                    missing: Vec::new(),
                    property_tests: 1,
                    unit_tests: 1,
                }),
                foundation_checks: Vec::new(),
                skipped: Vec::new(),
            })
            .expect("valid fast passed");
            report.working_tree = Some(sample_tree());
            report.scope.push(ScopeEntry {
                file,
                function,
                name: name.to_owned(),
                package,
                property_prefixes: vec![prop_prefix],
                target,
                unit_prefixes: vec![unit_prefix],
            });
            report.events = Some(PathBuf::from("target/rti/run-2/events.jsonl"));
            report
        }

        mod for_request {
            use super::{
                FunctionSelector, FunctionSelectors, Request, RetainedEvidence, RunOutcome,
                RunReport, ScopeFunctionRequest, ScopeRequest, Status, config, prop_assert,
                prop_assert_eq, proptest,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn initializes_incomplete_report_for_generated_requests(
                    reference in "[a-zA-Z0-9]{1,8}",
                    first in "fn_[a-z]{1,6}",
                    second in "fn_[a-z]{1,6}",
                ) {
                    let default_diff = RunReport::for_request(&Request::Diff(None));
                    prop_assert_eq!(
                        default_diff,
                        RunReport {
                            events: None,
                            outcome: RunOutcome::incomplete(None, RetainedEvidence::empty())
                                .expect("valid incomplete"),
                            scope: Vec::new(),
                            scope_request: None,
                            selection: "HEAD versus working source".to_owned(),
                            working_tree: None,
                        }
                    );

                    let diff = RunReport::for_request(&Request::Diff(Some(&reference)));
                    prop_assert_eq!(diff.outcome.status(), Status::Incomplete);
                    prop_assert_eq!(diff.selection, reference);
                    prop_assert_eq!(diff.scope_request, None);
                    prop_assert_eq!(diff.working_tree, None);

                    let all = RunReport::for_request(&Request::AllFunctions);
                    prop_assert_eq!(all.outcome.status(), Status::Incomplete);
                    prop_assert_eq!(all.selection, "all public functions");
                    prop_assert_eq!(all.scope_request, Some(ScopeRequest::AllFunctions));

                    let single = RunReport::for_request(&Request::Functions(
                        FunctionSelectors::single(
                            FunctionSelector::try_new("src/a.rs", &first).expect("valid"),
                        ),
                    ));
                    prop_assert_eq!(single.outcome.status(), Status::Incomplete);
                    prop_assert_eq!(single.selection, format!("{first} in src/a.rs"));
                    prop_assert_eq!(
                        single.scope_request,
                        Some(ScopeRequest::Function {
                            file: "src/a.rs".to_owned(),
                            function: first.clone(),
                        })
                    );

                    let mut batch = FunctionSelectors::single(
                        FunctionSelector::try_new("src/b.rs", &second).expect("valid"),
                    );
                    let inserted = batch.insert(
                        FunctionSelector::try_new("src/a.rs", &first).expect("valid"),
                    );
                    prop_assert!(inserted);
                    let multi = RunReport::for_request(&Request::Functions(batch));
                    prop_assert_eq!(multi.outcome.status(), Status::Incomplete);
                    prop_assert_eq!(
                        multi.selection,
                        format!("{first} in src/a.rs, {second} in src/b.rs")
                    );
                    prop_assert_eq!(
                        multi.scope_request,
                        Some(ScopeRequest::Functions {
                            functions: vec![
                                ScopeFunctionRequest {
                                    file: "src/a.rs".to_owned(),
                                    function: first,
                                },
                                ScopeFunctionRequest {
                                    file: "src/b.rs".to_owned(),
                                    function: second,
                                },
                            ],
                        })
                    );
                }
            }
        }

        mod record_incomplete {
            use super::{
                RetainedEvidence, RunOutcome, config, non_blank, populated_coverage_report,
                populated_fast_report, prop_assert_eq, proptest,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn marks_incomplete_and_retains_all_evidence_and_metadata(
                    name in "fn_[a-z]{1,6}",
                    diagnostic in "[a-z][a-z ]{0,23}",
                ) {
                    for base in [
                        populated_coverage_report(&name),
                        populated_fast_report(&name),
                    ] {
                        let retained = base.outcome.evidence().expect("evidence").clone();
                        let mut actual = base.clone();
                        actual.record_incomplete(non_blank(&diagnostic));
                        let mut expected = base;
                        expected.outcome =
                            RunOutcome::incomplete(Some(non_blank(&diagnostic)), retained)
                                .expect("valid incomplete");
                        prop_assert_eq!(&actual, &expected);

                        let mut from_incomplete = actual.clone();
                        from_incomplete.record_incomplete(non_blank("second"));
                        expected.outcome = RunOutcome::incomplete(
                            Some(non_blank("second")),
                            actual.outcome.evidence().expect("evidence").clone(),
                        )
                        .expect("valid incomplete");
                        prop_assert_eq!(&from_incomplete, &expected);

                        let mut from_superseded = actual;
                        from_superseded.record_superseded(non_blank(&diagnostic));
                        from_superseded.record_incomplete(non_blank("after superseded"));
                        expected.outcome = RunOutcome::incomplete(
                            Some(non_blank("after superseded")),
                            RetainedEvidence::empty(),
                        )
                        .expect("valid incomplete");
                        prop_assert_eq!(from_superseded, expected);
                    }
                }
            }
        }

        mod record_superseded {
            use super::{
                RunOutcome, RunReport, config, non_blank, populated_coverage_report,
                populated_fast_report, prop_assert_eq, proptest,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn discards_invalidated_evidence_while_preserving_scope_tree_request_and_events(
                    name in "fn_[a-z]{1,6}",
                    diagnostic in "[a-z][a-z ]{0,23}",
                ) {
                    for base in [
                        populated_coverage_report(&name),
                        populated_fast_report(&name),
                    ] {
                        let mut actual = base.clone();
                        actual.record_superseded(non_blank(&diagnostic));
                        let expected = RunReport {
                            events: base.events,
                            outcome: RunOutcome::superseded(non_blank(&diagnostic)),
                            scope: base.scope,
                            scope_request: base.scope_request,
                            selection: base.selection,
                            working_tree: base.working_tree,
                        };
                        prop_assert_eq!(actual, expected);
                    }
                }
            }
        }

        mod serialize {
            use super::{
                config, json, non_blank, populated_coverage_report, populated_fast_report,
                prop_assert, prop_assert_eq, proptest,
            };
            use serde_json::Value;

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn preserves_wire_invariants_across_verification_fast_and_superseded_reports(
                    name in "fn_[a-z]{1,6}",
                    diagnostic in "[a-z][a-z ]{0,23}",
                ) {
                    let cov = populated_coverage_report(&name);
                    let cov_json = serde_json::to_value(&cov).expect("serialize cov");
                    prop_assert_eq!(cov_json.get("status"), Some(&json!("passed")));
                    prop_assert!(cov_json.get("error").is_none());
                    prop_assert!(cov_json.get("tests").is_none());
                    prop_assert!(cov_json.get("coverage").is_some_and(Value::is_array));
                    prop_assert!(cov_json.get("skipped").is_some_and(Value::is_array));
                    prop_assert!(
                        cov_json
                            .get("zero_mutant_functions")
                            .is_some_and(Value::is_array)
                    );

                    let fast = populated_fast_report(&name);
                    let fast_json = serde_json::to_value(&fast).expect("serialize fast");
                    prop_assert_eq!(fast_json.get("status"), Some(&json!("passed")));
                    prop_assert!(fast_json.get("coverage").is_none());
                    prop_assert!(fast_json.get("error").is_none());
                    prop_assert!(fast_json.get("tests").is_some_and(Value::is_object));

                    let mut sup = cov;
                    sup.record_superseded(non_blank(&diagnostic));
                    let sup_json = serde_json::to_value(&sup).expect("serialize sup");
                    prop_assert_eq!(sup_json.get("status"), Some(&json!("superseded")));
                    prop_assert_eq!(sup_json.get("error"), Some(&json!(diagnostic)));
                    prop_assert_eq!(sup_json.get("foundation_checks"), Some(&json!([])));
                    prop_assert_eq!(sup_json.get("mutants"), Some(&json!([])));
                    prop_assert!(sup_json.get("coverage").is_none());
                    prop_assert!(sup_json.get("skipped").is_none());
                    prop_assert!(sup_json.get("tests").is_none());
                    prop_assert!(sup_json.get("zero_mutant_functions").is_none());
                }
            }
        }

        mod withdraw_unattested {
            use super::{
                RetainedEvidence, RunEvidence, RunOutcome, VerificationEvidence, config, non_blank,
                populated_coverage_report, populated_fast_report, prop_assert_eq, proptest,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn clears_only_unattested_claims_for_generated_reports(
                    name in "fn_[a-z]{1,6}",
                    diagnostic in "[a-z][a-z ]{0,23}",
                ) {
                    let mut completed_cov = populated_coverage_report(&name);
                    let cov_ev = completed_cov
                        .outcome
                        .evidence()
                        .expect("cov evidence")
                        .clone();
                    let verif = match cov_ev.detail {
                        RunEvidence::Verification(verif) => Some(verif),
                        RunEvidence::FastTests(_) => None,
                    }
                    .expect("populated_coverage_report always uses Verification");
                    let expected_cov_ev = RetainedEvidence {
                        detail: RunEvidence::Verification(VerificationEvidence {
                            coverage: verif.coverage,
                            mutants: Vec::new(),
                            zero_mutant_functions: verif.zero_mutant_functions,
                        }),
                        foundation_checks: Vec::new(),
                        skipped: cov_ev.skipped,
                    };
                    completed_cov.withdraw_unattested();
                    prop_assert_eq!(
                        completed_cov.outcome,
                        RunOutcome::incomplete(None, expected_cov_ev.clone())
                            .expect("valid incomplete")
                    );

                    let mut incomplete_cov = populated_coverage_report(&name);
                    incomplete_cov.record_incomplete(non_blank(&diagnostic));
                    incomplete_cov.withdraw_unattested();
                    prop_assert_eq!(
                        incomplete_cov.outcome,
                        RunOutcome::incomplete(Some(non_blank(&diagnostic)), expected_cov_ev)
                            .expect("valid incomplete")
                    );

                    let mut completed_fast = populated_fast_report(&name);
                    completed_fast.withdraw_unattested();
                    prop_assert_eq!(
                        completed_fast.outcome,
                        RunOutcome::incomplete(None, RetainedEvidence::empty())
                            .expect("valid incomplete")
                    );

                    let mut superseded = populated_coverage_report(&name);
                    superseded.record_superseded(non_blank(&diagnostic));
                    let before_superseded = superseded.clone();
                    superseded.withdraw_unattested();
                    prop_assert_eq!(superseded, before_superseded);
                }
            }
        }
    }

    mod skip_reason {
        use super::super::{SkipReason, SkippedFile};
        use crate::workspace::NonProductionReason;
        use proptest::test_runner::{Config, FileFailurePersistence};

        const ALL: [(SkipReason, &str); 5] = [
            (SkipReason::AuxiliaryNonRustFile, "auxiliary non-Rust file"),
            (
                SkipReason::NonProduction(NonProductionReason::IneligibleCargoTarget),
                "ineligible Cargo target",
            ),
            (
                SkipReason::NonProduction(NonProductionReason::NonProductionCargoTarget),
                "non-production Cargo target",
            ),
            (
                SkipReason::NonProduction(NonProductionReason::NonWorkspaceCargoPackage),
                "non-workspace Cargo package",
            ),
            (
                SkipReason::NonWorkspaceCargoManifest,
                "non-workspace Cargo manifest",
            ),
        ];

        fn config() -> Config {
            Config {
                cases: 16,
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                    "proptest-regressions/lib.txt",
                ))),
                ..Config::default()
            }
        }

        mod as_str {
            use super::{ALL, config};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn maps_every_variant_to_distinct_nonblank_label(prefix in "[a-z]{1,8}") {
                    for (reason, expected) in ALL {
                        prop_assert_eq!(reason.as_str(), expected);
                        prop_assert!(!reason.as_str().trim().is_empty());
                        prop_assert_eq!(
                            format!("{prefix}:{}", reason.as_str()),
                            format!("{prefix}:{expected}")
                        );
                    }
                }
            }
        }

        mod display {
            mod fmt {
                use super::super::{ALL, config};
                use proptest::prelude::*;

                proptest! {
                    #![proptest_config(config())]
                    #[test]
                    fn matches_as_str_for_every_variant(prefix in "[a-z]{1,8}") {
                        for (reason, expected) in ALL {
                            prop_assert_eq!(reason.to_string(), expected);
                            prop_assert_eq!(
                                format!("{prefix}:{reason}"),
                                format!("{prefix}:{expected}")
                            );
                        }
                    }
                }
            }
        }

        mod serialize {
            #![expect(
                clippy::expect_used,
                reason = "JSON serialization of SkipReason and SkippedFile is infallible"
            )]
            use super::{ALL, SkippedFile, config};
            use proptest::prelude::*;
            use serde_json::json;
            use std::path::PathBuf;

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn serializes_reason_and_skipped_file_for_every_variant(
                    path in "[a-z]{1,6}/[a-z]{1,6}\\.txt",
                ) {
                    for (reason, expected) in ALL {
                        prop_assert_eq!(
                            serde_json::to_value(reason).expect("serialize SkipReason"),
                            json!(expected)
                        );
                        let skipped = SkippedFile {
                            path: PathBuf::from(&path),
                            reason,
                        };
                        prop_assert_eq!(
                            serde_json::to_value(&skipped).expect("serialize SkippedFile"),
                            json!({"path": path, "reason": expected})
                        );
                    }
                }
            }
        }
    }
}
