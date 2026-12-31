//! Typed run-report primitives and models produced by foreground verification.

use super::Request;
use crate::Status;
use crate::checkout::GitTreeId;
use crate::coverage::{CoverageRow, TestsReport};
use crate::mutation::MutantId;
use crate::selection::{FunctionIdentity, TestPrefix};
use crate::workspace::{NonProductionReason, PackageName, SourcePath, TargetName};
use crate::{CheckEvidence, NonBlankText, PropertyOutcome, UnitOutcome};
use core::fmt::{self, Display};
use core::num::NonZeroUsize;
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::path::PathBuf;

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

/// Typed foreground verification report returned by the driver and serialized at egress.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RunReport {
    /// Per-function isolated coverage rows when coverage executed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Vec<CoverageRow>>,
    /// Diagnostic recorded when a run is incomplete or superseded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Path to the append-only `events.jsonl` journal created for this run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<PathBuf>,
    /// Source-independent foundation checks attested for declaration changes.
    pub foundation_checks: Vec<String>,
    /// Corroborated mutation observations emitted by the campaign.
    pub mutants: Vec<MutantReport>,
    /// Selected production functions and their attributable test suites.
    pub scope: Vec<ScopeEntry>,
    /// Explicit non-diff scope selector when `--function` or `--all-functions` was used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_request: Option<ScopeRequest>,
    /// Human-readable description of the requested scope or Git comparison.
    pub selection: String,
    /// Non-production files skipped cleanly during diff scoping.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedFile>,
    /// Closed terminal status; journal publication verifies it via `Journal::finish` on egress.
    pub status: Status,
    /// Aggregate test-only verification summary when fast test mode executed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<TestsReport>,
    /// Captured working tree Git object ID, or `None` if failure occurred before capture.
    pub working_tree: Option<GitTreeId>,
    /// Selected production functions whose spans yielded zero viable mutation sites.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub zero_mutant_functions: Vec<ZeroMutantFunction>,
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
            coverage: None,
            error: None,
            events: None,
            foundation_checks: Vec::new(),
            mutants: Vec::new(),
            scope: Vec::new(),
            scope_request: ScopeRequest::from_request(request),
            selection,
            skipped: Vec::new(),
            status: Status::Incomplete,
            tests: None,
            working_tree: None,
            zero_mutant_functions: Vec::new(),
        }
    }

    /// Record an incomplete diagnostic while retaining already-confirmed evidence.
    #[inline]
    pub(super) fn record_incomplete(&mut self, error: String) {
        self.status = Status::Incomplete;
        self.error = Some(error);
    }

    /// Record a superseded diagnostic and discard all evidence invalidated by newer edits.
    #[inline]
    pub(super) fn record_superseded(&mut self, error: String) {
        self.mutants.clear();
        self.foundation_checks.clear();
        self.coverage = None;
        self.tests = None;
        self.skipped.clear();
        self.zero_mutant_functions.clear();
        self.status = Status::Superseded;
        self.error = Some(error);
    }

    /// Withdraw unattested mutation, foundation, and aggregate test claims without dropping the diagnostic.
    #[inline]
    pub(super) fn withdraw_unattested(&mut self) {
        self.mutants.clear();
        self.foundation_checks.clear();
        self.tests = None;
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

    mod run_report {
        #![expect(
            clippy::expect_used,
            reason = "fixed test report fixtures are valid and JSON serialization is infallible"
        )]
        use super::super::{
            MutantReport, RunReport, ScopeEntry, ScopeFunctionRequest, ScopeRequest, SkipReason,
            SkippedFile, ZeroMutantFunction,
        };
        use crate::CheckEvidence;
        use crate::Status;
        use crate::checkout::GitTreeId;
        use crate::coverage::{
            AxisCoverage, CombinedCoverage, CoverageDetail, CoverageRow, FunctionHit, LineSpan,
            Metrics, SuiteCoverage, TestsReport,
        };
        use crate::driver::{FunctionSelector, FunctionSelectors, Request};
        use crate::mutation::MutantId;
        use crate::selection::{FunctionIdentity, TestName, TestPrefix};
        use crate::workspace::{PackageName, SourcePath, TargetName};
        use serde_json::json;
        use std::path::PathBuf;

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
            report.status = Status::Passed;
            report.working_tree = Some(sample_tree());
            report.scope.push(ScopeEntry {
                file: file.clone(),
                function: demo_fn.clone(),
                name: "demo".to_owned(),
                package: package.clone(),
                property_prefixes: vec![prop_prefix],
                target: target.clone(),
                unit_prefixes: vec![unit_prefix],
            });
            report.scope.push(ScopeEntry {
                file: file.clone(),
                function: noop_fn.clone(),
                name: "noop".to_owned(),
                package: package.clone(),
                property_prefixes: vec![noop_prop],
                target: target.clone(),
                unit_prefixes: vec![noop_unit],
            });
            report.foundation_checks.push("cargo check".to_owned());
            report.mutants.push(MutantReport {
                detail: json!("proof witness"),
                evidence: CheckEvidence::Proof,
                file: file.clone(),
                function: demo_fn.clone(),
                id: MutantId::try_new("m-1".to_owned()).expect("valid id"),
                location: None,
                original: ">".to_owned(),
                replacement: ">=".to_owned(),
            });
            let unit_test = TestName::try_new("tests::demo::unit_case".to_owned()).expect("valid");
            let prop_test =
                TestName::try_new("proptests::demo::prop_case".to_owned()).expect("valid");
            report.coverage = Some(vec![CoverageRow {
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
                function: demo_fn,
                package,
                span_lines: LineSpan::try_new(1, 5).expect("valid span"),
                target,
            }]);
            report.skipped.push(SkippedFile {
                path: PathBuf::from("README.md"),
                reason: SkipReason::AuxiliaryNonRustFile,
            });
            report
                .zero_mutant_functions
                .push(ZeroMutantFunction::no_viable_sites(file, noop_fn));
            report.events = Some(PathBuf::from("target/rti/run-1/events.jsonl"));
            report
        }

        fn populated_fast_report() -> RunReport {
            let file = SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path");
            let function = FunctionIdentity::try_new("pkg::demo".to_owned()).expect("valid fn");
            let package = PackageName::try_new("pkg".to_owned()).expect("valid pkg");
            let target = TargetName::try_new("pkg".to_owned()).expect("valid target");
            let unit_prefix = TestPrefix::try_new("tests::demo::".to_owned()).expect("valid");
            let prop_prefix = TestPrefix::try_new("proptests::demo::".to_owned()).expect("valid");
            let mut report = RunReport::for_request(&Request::AllFunctions);
            report.status = Status::Passed;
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
            report.tests = Some(TestsReport {
                failures: Vec::new(),
                missing: Vec::new(),
                property_tests: 1,
                unit_tests: 1,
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
                assert_eq!(default_diff.status, Status::Incomplete);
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
            use super::{Status, populated_coverage_report, populated_fast_report};

            #[test]
            fn marks_incomplete_with_diagnostic_while_retaining_all_evidence_and_metadata() {
                for base in [populated_coverage_report(), populated_fast_report()] {
                    let mut actual = base.clone();
                    actual.record_incomplete("interrupted".to_owned());
                    let mut expected = base;
                    expected.status = Status::Incomplete;
                    expected.error = Some("interrupted".to_owned());
                    assert_eq!(actual, expected);
                }
            }
        }

        mod record_superseded {
            use super::{RunReport, Status, populated_coverage_report, populated_fast_report};

            #[test]
            fn discards_invalidated_evidence_while_preserving_scope_tree_request_and_events() {
                for base in [populated_coverage_report(), populated_fast_report()] {
                    let mut actual = base.clone();
                    actual.record_superseded("superseded: edit".to_owned());
                    let expected = RunReport {
                        coverage: None,
                        error: Some("superseded: edit".to_owned()),
                        events: base.events,
                        foundation_checks: Vec::new(),
                        mutants: Vec::new(),
                        scope: base.scope,
                        scope_request: base.scope_request,
                        selection: base.selection,
                        skipped: Vec::new(),
                        status: Status::Superseded,
                        tests: None,
                        working_tree: base.working_tree,
                        zero_mutant_functions: Vec::new(),
                    };
                    assert_eq!(actual, expected);
                }
            }
        }

        mod withdraw_unattested {
            use super::{RunReport, populated_coverage_report, populated_fast_report};

            #[test]
            fn clears_mutants_foundation_and_tests_while_preserving_scope_tree_request_and_events()
            {
                for mut base in [populated_coverage_report(), populated_fast_report()] {
                    base.error = Some("prior cause".to_owned());
                    let mut actual = base.clone();
                    actual.withdraw_unattested();
                    let expected = RunReport {
                        coverage: base.coverage,
                        error: base.error,
                        events: base.events,
                        foundation_checks: Vec::new(),
                        mutants: Vec::new(),
                        scope: base.scope,
                        scope_request: base.scope_request,
                        selection: base.selection,
                        skipped: base.skipped,
                        status: base.status,
                        tests: None,
                        working_tree: base.working_tree,
                        zero_mutant_functions: base.zero_mutant_functions,
                    };
                    assert_eq!(actual, expected);
                }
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

    mod run_report {
        #![expect(
            clippy::expect_used,
            reason = "generated report fixtures are valid and JSON serialization is infallible"
        )]
        use super::super::{
            MutantReport, RunReport, ScopeEntry, ScopeFunctionRequest, ScopeRequest, SkipReason,
            SkippedFile, ZeroMutantFunction,
        };
        use crate::CheckEvidence;
        use crate::Status;
        use crate::checkout::GitTreeId;
        use crate::coverage::{
            AxisCoverage, CombinedCoverage, CoverageDetail, CoverageRow, FunctionHit, LineSpan,
            Metrics, SuiteCoverage, TestsReport,
        };
        use crate::driver::{FunctionSelector, FunctionSelectors, Request};
        use crate::mutation::MutantId;
        use crate::selection::{FunctionIdentity, TestName, TestPrefix};
        use crate::workspace::{PackageName, SourcePath, TargetName};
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
            let mut report = RunReport::for_request(&Request::Diff(Some(name)));
            report.status = Status::Passed;
            report.working_tree = Some(sample_tree());
            report.scope.push(ScopeEntry {
                file: file.clone(),
                function: demo_fn.clone(),
                name: name.to_owned(),
                package: package.clone(),
                property_prefixes: vec![prop_prefix],
                target: target.clone(),
                unit_prefixes: vec![unit_prefix],
            });
            report.scope.push(ScopeEntry {
                file: file.clone(),
                function: noop_fn.clone(),
                name: noop_name,
                package: package.clone(),
                property_prefixes: vec![noop_prop],
                target: target.clone(),
                unit_prefixes: vec![noop_unit],
            });
            report.foundation_checks.push("cargo check".to_owned());
            report.mutants.push(MutantReport {
                detail: json!("proof witness"),
                evidence: CheckEvidence::Proof,
                file: file.clone(),
                function: demo_fn.clone(),
                id: MutantId::try_new("m-1".to_owned()).expect("valid id"),
                location: None,
                original: ">".to_owned(),
                replacement: ">=".to_owned(),
            });
            let unit_test =
                TestName::try_new(format!("tests::{name}::unit_case")).expect("valid unit test");
            let prop_test = TestName::try_new(format!("proptests::{name}::prop_case"))
                .expect("valid prop test");
            report.coverage = Some(vec![CoverageRow {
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
                function: demo_fn,
                package,
                span_lines: LineSpan::try_new(1, 5).expect("valid span"),
                target,
            }]);
            report.skipped.push(SkippedFile {
                path: PathBuf::from("README.md"),
                reason: SkipReason::AuxiliaryNonRustFile,
            });
            report
                .zero_mutant_functions
                .push(ZeroMutantFunction::no_viable_sites(file, noop_fn));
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
            report.status = Status::Passed;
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
            report.tests = Some(TestsReport {
                failures: Vec::new(),
                missing: Vec::new(),
                property_tests: 1,
                unit_tests: 1,
            });
            report.events = Some(PathBuf::from("target/rti/run-2/events.jsonl"));
            report
        }

        mod for_request {
            use super::{
                FunctionSelector, FunctionSelectors, Request, RunReport, ScopeFunctionRequest,
                ScopeRequest, Status, config, prop_assert, prop_assert_eq, proptest,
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
                            coverage: None,
                            error: None,
                            events: None,
                            foundation_checks: Vec::new(),
                            mutants: Vec::new(),
                            scope: Vec::new(),
                            scope_request: None,
                            selection: "HEAD versus working source".to_owned(),
                            skipped: Vec::new(),
                            status: Status::Incomplete,
                            tests: None,
                            working_tree: None,
                            zero_mutant_functions: Vec::new(),
                        }
                    );

                    let diff = RunReport::for_request(&Request::Diff(Some(&reference)));
                    prop_assert_eq!(diff.status, Status::Incomplete);
                    prop_assert_eq!(diff.selection, reference);
                    prop_assert_eq!(diff.scope_request, None);
                    prop_assert_eq!(diff.working_tree, None);

                    let all = RunReport::for_request(&Request::AllFunctions);
                    prop_assert_eq!(all.status, Status::Incomplete);
                    prop_assert_eq!(all.selection, "all public functions");
                    prop_assert_eq!(all.scope_request, Some(ScopeRequest::AllFunctions));

                    let single = RunReport::for_request(&Request::Functions(
                        FunctionSelectors::single(
                            FunctionSelector::try_new("src/a.rs", &first).expect("valid"),
                        ),
                    ));
                    prop_assert_eq!(single.status, Status::Incomplete);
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
                    prop_assert_eq!(multi.status, Status::Incomplete);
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
                Status, config, populated_coverage_report, populated_fast_report, prop_assert_eq,
                proptest,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn marks_incomplete_and_retains_all_evidence_and_metadata(
                    name in "fn_[a-z]{1,6}",
                    diagnostic in "[a-z ]{1,24}",
                ) {
                    for base in [
                        populated_coverage_report(&name),
                        populated_fast_report(&name),
                    ] {
                        let mut actual = base.clone();
                        actual.record_incomplete(diagnostic.clone());
                        let mut expected = base;
                        expected.status = Status::Incomplete;
                        expected.error = Some(diagnostic.clone());
                        prop_assert_eq!(actual, expected);
                    }
                }
            }
        }

        mod record_superseded {
            use super::{
                RunReport, Status, config, populated_coverage_report, populated_fast_report,
                prop_assert_eq, proptest,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn discards_invalidated_evidence_while_preserving_scope_tree_request_and_events(
                    name in "fn_[a-z]{1,6}",
                    diagnostic in "[a-z ]{1,24}",
                ) {
                    for base in [
                        populated_coverage_report(&name),
                        populated_fast_report(&name),
                    ] {
                        let mut actual = base.clone();
                        actual.record_superseded(diagnostic.clone());
                        let expected = RunReport {
                            coverage: None,
                            error: Some(diagnostic.clone()),
                            events: base.events,
                            foundation_checks: Vec::new(),
                            mutants: Vec::new(),
                            scope: base.scope,
                            scope_request: base.scope_request,
                            selection: base.selection,
                            skipped: Vec::new(),
                            status: Status::Superseded,
                            tests: None,
                            working_tree: base.working_tree,
                            zero_mutant_functions: Vec::new(),
                        };
                        prop_assert_eq!(actual, expected);
                    }
                }
            }
        }

        mod withdraw_unattested {
            use super::{
                RunReport, config, populated_coverage_report, populated_fast_report,
                prop_assert_eq, proptest,
            };

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn clears_only_unattested_claims_for_generated_reports(
                    name in "fn_[a-z]{1,6}",
                    diagnostic in "[a-z ]{1,24}",
                ) {
                    for mut base in [
                        populated_coverage_report(&name),
                        populated_fast_report(&name),
                    ] {
                        base.error = Some(diagnostic.clone());
                        let mut actual = base.clone();
                        actual.withdraw_unattested();
                        let expected = RunReport {
                            coverage: base.coverage,
                            error: base.error,
                            events: base.events,
                            foundation_checks: Vec::new(),
                            mutants: Vec::new(),
                            scope: base.scope,
                            scope_request: base.scope_request,
                            selection: base.selection,
                            skipped: base.skipped,
                            status: base.status,
                            tests: None,
                            working_tree: base.working_tree,
                            zero_mutant_functions: base.zero_mutant_functions,
                        };
                        prop_assert_eq!(actual, expected);
                    }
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
