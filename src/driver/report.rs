//! Typed run-report primitives and models produced by foreground verification.

use super::Request;
use crate::Status;
use crate::checkout::GitTreeId;
use crate::coverage::{CoverageRow, TestsReport};
use crate::mutation::MutantId;
use crate::selection::{FunctionIdentity, TestPrefix};
use crate::workspace::{NonProductionReason, PackageName, SourcePath, TargetName};
use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};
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
