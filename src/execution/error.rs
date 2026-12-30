//! Typed error hierarchy for mutation campaign execution, harness, and verification.

use super::harness::PackageIdError;
use crate::SuiteClass;
use crate::artifacts::ArtifactsError;
use crate::checkout::CheckoutError;
use crate::discovery::DiscoveryError;
use crate::equivalent::EquivalentError;
use crate::mutation::MutantId;
use crate::workspace::PackageName;
use core::fmt;
use core::num::TryFromIntError;
use core::str::Utf8Error;
use serde_json::Value;
use std::env::{JoinPathsError, VarError};
use std::io;
use std::path::PathBuf;
use std::string::FromUtf8Error;

/// One selected mutant whose corroboration failed during a campaign run.
#[derive(Debug)]
pub struct IncompleteMutant {
    /// Underlying corroboration failure for this mutant.
    pub cause: Box<ExecutionError>,
    /// Validated identifier of the incomplete mutant.
    pub id: MutantId,
}

impl fmt::Display for IncompleteMutant {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.id, crate::format_error_chain(&self.cause))
    }
}

/// Format a list of incomplete per-mutant failures for `ExecutionError::IncompleteMutants`.
fn fmt_incomplete_mutants(failures: &[IncompleteMutant]) -> String {
    failures
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Format missing mutant identifiers with debug string quoting matching legacy reports.
fn fmt_missing_ids(ids: &[MutantId]) -> String {
    format!(
        "{:?}",
        ids.iter()
            .map(|id| id.as_inner().as_str())
            .collect::<Vec<_>>()
    )
}

/// Failure running a mutation campaign, verifying targets, or executing isolated mutant test suites.
#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    /// Active Rust edit in `in-place-original.json` did not match any selected candidate.
    #[error("active Rust edit does not match the selection")]
    ActiveEditMismatch,
    /// More than one selected candidate matched the active Rust edit.
    #[error("ambiguous active Rust edit")]
    AmbiguousActiveEdit,
    /// Cargo emitted more than one test artifact matching the target name and kind.
    #[error("ambiguous Cargo test artifact for {target}")]
    AmbiguousTestArtifact {
        /// Selected Cargo target name.
        target: String,
    },
    /// Cargo target or cached artifact validation failed.
    #[error(transparent)]
    Artifacts(#[from] ArtifactsError),
    /// Original unmutated test suite failed to pass every selected test.
    #[error("original tests did not all pass: {stdout} {stderr}")]
    BaselineTestsFailed {
        /// Captured test standard error.
        stderr: String,
        /// Captured test standard output.
        stdout: String,
    },
    /// Shared baseline verification timed out before completing.
    #[error("shared baseline for {package} timed out after {timeout_secs}s")]
    BaselineTimedOut {
        /// Package whose baseline exceeded its timeout.
        package: PackageName,
        /// Timeout duration in seconds.
        timeout_secs: u64,
    },
    /// Proxied `cargo-verus` inner Cargo invocation terminated without an exit code.
    #[error("Cargo was interrupted")]
    CargoInterrupted,
    /// Checkout supervision or input validation failed.
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    /// Mutation runner discovery or configuration failed.
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
    /// Selected campaign contained duplicate candidate IDs.
    #[error("duplicate challenge")]
    DuplicateChallenge,
    /// Test binary reported the same libtest name more than once.
    #[error("duplicate libtest name {name}")]
    DuplicateLibtestName {
        /// Duplicated libtest name.
        name: String,
    },
    /// Libtest `--list` emitted an empty test name.
    #[error("empty libtest name")]
    EmptyLibtestName,
    /// `cargo pkgid` returned an empty package identifier.
    #[error("Cargo returned an empty package ID")]
    EmptyPackageId {
        /// Underlying package identifier validation error.
        #[source]
        source: PackageIdError,
    },
    /// Target group passed to baseline verification was empty.
    #[error("empty selected Cargo target")]
    EmptySelectedTarget,
    /// Campaign execution received an empty list of selected challenges.
    #[error("empty mutation selection")]
    EmptySelection,
    /// `rustc --print sysroot` returned an empty path.
    #[error("rustc returned an empty sysroot")]
    EmptySysroot,
    /// `rustc --print target-libdir` returned an empty path.
    #[error("rustc returned an empty target-libdir")]
    EmptyTargetLibdir,
    /// Equivalence-policy baseline or lint check failed.
    #[error(transparent)]
    Equivalent(#[from] EquivalentError),
    /// Native mutation runner outcome disagreed with the recorded oracle evidence.
    #[error("fork and oracle disagree on {id}")]
    ForkAndOracleDisagree {
        /// Mutant identifier whose runner and oracle verdicts disagreed.
        id: MutantId,
    },
    /// UTF-8 decoding failed for an owned command output buffer.
    #[error(transparent)]
    FromUtf8(#[from] FromUtf8Error),
    /// One or more mutants failed corroboration during report validation.
    #[error("incomplete mutants: {}", fmt_incomplete_mutants(failures))]
    IncompleteMutants {
        /// Ordered typed per-mutant corroboration failures.
        failures: Vec<IncompleteMutant>,
    },
    /// Cargo compiler-artifact record supplied a non-string `package_id` JSON value.
    #[error("cargo artifact returned a non-string package_id")]
    InvalidArtifactPackageId,
    /// Persisted parallel execution plan violated worker or solver thread invariants.
    #[error("invalid parallel execution plan")]
    InvalidParallelPlan,
    /// Persisted `{id}.scope.json` external suite target conflicted with the challenge's scope.
    #[error("persisted {suite} suite scope for {id} conflicts with challenge target")]
    InvalidPersistedSuiteScope {
        /// Mutant identifier whose persisted scope was invalid.
        id: MutantId,
        /// Suite class whose external target conflicted with the challenge.
        suite: SuiteClass,
    },
    /// Mutation runner exited unexpectedly or emitted an invalid report schema version.
    #[error("invalid runner report or exit: {diagnostic}")]
    InvalidRunnerReport {
        /// Captured runner exit status and output streams.
        diagnostic: String,
    },
    /// `RTI_VERUS_THREADS` environment variable was set to a non-positive or malformed value.
    #[error("invalid RTI_VERUS_THREADS value {value:?}; expected a positive integer")]
    InvalidVerusThreads {
        /// Raw lossy value read from `RTI_VERUS_THREADS`.
        value: String,
    },
    /// Filesystem or subprocess I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Joining platform dynamic-library search paths failed.
    #[error(transparent)]
    JoinPaths(#[from] JoinPathsError),
    /// JSON serialization or deserialization failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Adding `--cap-lints allow` altered the discovered test inventory on the original source.
    #[error(
        "root lint cap changed the original {}test inventory",
        if *external { "external " } else { "" }
    )]
    LintCapChangedInventory {
        /// Whether the drift occurred on an external `[[test]]` target.
        external: bool,
    },
    /// Libtest `--list` emitted a test name that is not a valid Rust identifier path.
    #[error("malformed libtest name {name:?}")]
    MalformedLibtestName {
        /// Malformed test name emitted by libtest `--list`.
        name: String,
    },
    /// Cargo artifact `manifest_path` had no parent directory.
    #[error("manifest has no parent")]
    ManifestHasNoParent,
    /// Oracle receipt on disk belonged to a different mutant ID than expected.
    #[error("misattributed oracle receipt")]
    MisattributedOracleReceipt,
    /// Cargo compiler-artifact record lacked a `manifest_path` string.
    #[error("missing artifact manifest")]
    MissingArtifactManifest,
    /// Recovery record `in-place-original.json` lacked its `file` string.
    #[error("missing backup filename")]
    MissingBackupFilename,
    /// Shared baseline scope file was absent when a parallel worker verified its baseline.
    #[error("missing baseline scope for {id}")]
    MissingBaselineScope {
        /// Mutant identifier whose baseline scope file was missing.
        id: MutantId,
    },
    /// Spawned test subprocess lacked a piped stderr handle.
    #[error("missing child stderr pipe")]
    MissingChildStderrPipe,
    /// Spawned test subprocess lacked a piped stdout handle.
    #[error("missing child stdout pipe")]
    MissingChildStdoutPipe,
    /// Proxied `cargo-verus` invocation omitted its inner Cargo subcommand argument.
    #[error("missing inner Cargo command")]
    MissingInnerCargoCommand,
    /// Runner report omitted results for one or more selected mutant IDs.
    #[error("missing mutant results: {}", fmt_missing_ids(ids))]
    MissingMutantResults {
        /// Missing mutant identifiers.
        ids: Vec<MutantId>,
    },
    /// Runner result row lacked a `mutant` object or `mutant.id` string.
    #[error("missing mutant ID")]
    MissingMutantId,
    /// Recovery record `in-place-original.json` lacked its `original` text.
    #[error("missing mutation backup")]
    MissingMutationBackup,
    /// Oracle receipt file for a reported mutant could not be read.
    #[error("missing oracle receipt for {id}")]
    MissingOracleReceipt {
        /// Mutant identifier whose receipt file could not be read.
        id: MutantId,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Runner result row lacked an `outcome` string.
    #[error("missing runner outcome")]
    MissingRunnerOutcome,
    /// Runner JSON report lacked its `results` array.
    #[error("missing runner results")]
    MissingRunnerResults,
    /// Cargo build emitted no matching test executable artifact.
    #[error("Cargo did not identify a selected test executable")]
    MissingTestExecutable,
    /// Mutating the source altered the set of matching unit or property test names.
    #[error("mutant changed test inventory for {id}")]
    MutantChangedTestInventory {
        /// Mutant identifier whose test inventory changed.
        id: MutantId,
    },
    /// Runner report returned a mutated definition different from the selected candidate.
    #[error("mutant definition changed for {id}")]
    MutantDefinitionChanged {
        /// Mutant identifier whose definition changed.
        id: MutantId,
    },
    /// Runner reported a non-terminal or failed mutant outcome (such as timeout or infrastructure failure).
    #[error("{id} incomplete: {outcome}, see {log}")]
    MutantIncomplete {
        /// Mutant identifier.
        id: MutantId,
        /// Runner-reported log value.
        log: Value,
        /// Runner-reported outcome string.
        outcome: String,
    },
    /// Computing the end byte offset of a mutation replacement overflowed `usize`.
    #[error("mutation end exceeds address space")]
    MutationEndOverflow,
    /// Verus build exited 0 without reporting at least one verified item and zero errors.
    #[error("no positive verification summary for {key}")]
    NoPositiveVerificationSummary {
        /// Baseline or mutant verification key.
        key: String,
    },
    /// Unit and property test name sets overlapped within the same test binary.
    #[error("unit and property scopes overlapped")]
    OverlappingSuiteScopes,
    /// `cargo pkgid` failed for the selected package.
    #[error("Cargo could not resolve package {package}: {diagnostic}")]
    PackageResolveFailed {
        /// Captured `cargo pkgid` diagnostic.
        diagnostic: String,
        /// Cargo package name.
        package: String,
    },
    /// Parallel mutation coordinator received an interruption signal.
    #[error("parallel mutation campaign interrupted")]
    ParallelCancelled,
    /// Isolated mutation worker observed an invalid or incomplete lifecycle transition.
    #[error("worker {worker} lifecycle failed: {detail}")]
    ParallelLifecycle {
        /// Diagnostic describing the lifecycle mismatch.
        detail: String,
        /// Zero-based worker index.
        worker: usize,
    },
    /// Background thread executing one isolated mutation worker panicked.
    #[error("mutation worker {worker} panicked")]
    ParallelWorkerPanicked {
        /// Zero-based worker index.
        worker: usize,
    },
    /// Native runner exit status disagreed with the aggregate proof-kill outcomes.
    #[error("runner exit disagrees with reported mutation outcomes")]
    RunnerExitDisagrees,
    /// Native runner stdout could not be parsed as a JSON summary report.
    #[error("runner failed before completion: {diagnostic}")]
    RunnerReportParse {
        /// Captured runner exit status and output streams.
        diagnostic: String,
        /// Underlying JSON parse error.
        #[source]
        source: serde_json::Error,
    },
    /// `rustc --print target-libdir --print sysroot` exited with a non-zero status.
    #[error("rustc could not report library directories: {diagnostic}")]
    RustcLibraryDirsFailed {
        /// Captured `rustc` diagnostic.
        diagnostic: String,
    },
    /// Output directory already contained a receipt file for a selected mutant before execution.
    #[error("stale receipt for {id}")]
    StaleReceipt {
        /// Mutant identifier with a pre-existing receipt.
        id: MutantId,
    },
    /// Background thread draining a test subprocess stderr pipe panicked.
    #[error("stderr reader panicked")]
    StderrReaderPanicked,
    /// Background thread draining a test subprocess stdout pipe panicked.
    #[error("stdout reader panicked")]
    StdoutReaderPanicked,
    /// Worker thread running one of the mutant test suites panicked.
    #[error("{suite} suite worker panicked")]
    SuiteWorkerPanicked {
        /// Suite class whose worker thread panicked.
        suite: SuiteClass,
    },
    /// Building the selected Cargo test target failed without an attributable structural rejection.
    #[error("building {target} tests failed: {diagnostic}")]
    TestBuildFailed {
        /// Filtered compiler diagnostic output.
        diagnostic: String,
        /// Cargo target name.
        target: String,
    },
    /// Listing test names from a compiled libtest binary failed.
    #[error("test listing failed: {diagnostic}")]
    TestListingFailed {
        /// Captured libtest output.
        diagnostic: String,
    },
    /// Converting a subprocess exit status code to `u8` failed.
    #[error(transparent)]
    TryFromInt(#[from] TryFromIntError),
    /// Individual libtest execution exited without a recognizable single-test pass or fail summary.
    #[error(
        "{name} returned {status} without an attributable libtest result; see {}",
        log.display()
    )]
    UnattributableTestResult {
        /// Path to the retained suite log file.
        log: PathBuf,
        /// Exact test name executed.
        name: String,
        /// Formatted process exit status.
        status: String,
    },
    /// Verus failed on a mutant without a verifiable obligation failure or physical type rejection.
    #[error("unattributed Verus failure for {key}")]
    UnattributedVerusFailure {
        /// Mutant verification key.
        key: String,
    },
    /// Re-running a structurally rejected mutant with physical diagnostic paths failed to confirm the error.
    #[error("could not confirm the type error at the mutation's physical source path")]
    UnconfirmedPhysicalTypeError,
    /// Proxied `cargo-verus` received an inner subcommand other than `check` or `metadata`.
    #[error("unexpected cargo-verus operation {operation}")]
    UnexpectedCargoVerusOperation {
        /// Observed subcommand spelling.
        operation: String,
    },
    /// Libtest `--list` emitted an entry kind other than `test` or `benchmark`.
    #[error("unexpected libtest listing kind {kind}")]
    UnexpectedLibtestKind {
        /// Observed listing entry kind.
        kind: String,
    },
    /// Oracle callback was invoked with a mutant ID absent from `campaign.json`.
    #[error("unexpected mutation ID")]
    UnexpectedMutationId,
    /// Runner report contained an unknown or duplicated mutant ID.
    #[error("unexpected or duplicate runner result")]
    UnexpectedOrDuplicateResult,
    /// Oracle invoked with an unrecognized phase name.
    #[error("unknown oracle phase {phase}")]
    UnknownOraclePhase {
        /// Observed phase name.
        phase: String,
    },
    /// Oracle resolved a package name with no selected challenges in `campaign.json`.
    #[error("unknown package {package}")]
    UnknownPackage {
        /// Package name.
        package: String,
    },
    /// Proof-killed mutant lacked a valid located kill kind and positive line number.
    #[error("unlocated proof rejection for {id}")]
    UnlocatedProofRejection {
        /// Mutant identifier.
        id: MutantId,
    },
    /// Libtest `--list` line did not end with `: <kind>`.
    #[error("unrecognized libtest listing")]
    UnrecognizedLibtestListing,
    /// Proxied `cargo-verus` build requested an unsupported Cargo target kind.
    #[error("unsupported Verus target {target}")]
    UnsupportedVerusTarget {
        /// Observed target kind string.
        target: String,
    },
    /// UTF-8 decoding failed for a borrowed byte slice.
    #[error(transparent)]
    Utf8(#[from] Utf8Error),
    /// Required environment variable was missing or not valid UTF-8.
    #[error(transparent)]
    Var(#[from] VarError),
    /// Verus verification failed for a baseline or mutant obligation.
    #[error("Verus verification failed for {key}")]
    VerusVerificationFailed {
        /// Baseline or mutant verification key.
        key: String,
    },
    /// Unmutated worker clone test inventory disagreed with the persisted shared baseline scope.
    #[error("worker clone baseline test inventory diverged for {id}")]
    WorkerBaselineInventoryMismatch {
        /// Mutant identifier whose worker baseline test inventory differed.
        id: MutantId,
    },
}

#[cfg(test)]
mod tests {
    mod incomplete_mutant {
        mod fmt {
            mod display {
                mod fmt {
                    #![expect(
                        clippy::expect_used,
                        reason = "fixed valid mutant IDs construct error formatting fixtures"
                    )]
                    use crate::execution::error::{ExecutionError, IncompleteMutant};
                    use crate::mutation::MutantId;
                    use std::io;

                    #[test]
                    fn formats_single_incomplete_mutant_with_nested_cause_chain() {
                        let first = MutantId::try_new("mut-1".to_owned()).expect("valid id");
                        let entry = IncompleteMutant {
                            cause: Box::new(ExecutionError::MissingOracleReceipt {
                                id: first.clone(),
                                source: io::Error::other("disk full"),
                            }),
                            id: first,
                        };
                        assert_eq!(
                            entry.to_string(),
                            "mut-1: missing oracle receipt for mut-1: disk full"
                        );
                    }

                    #[test]
                    fn formats_incomplete_mutants_collection_with_cause_chains() {
                        let first = MutantId::try_new("mut-1".to_owned()).expect("valid id");
                        let second = MutantId::try_new("mut-2".to_owned()).expect("valid id");
                        let batch = ExecutionError::IncompleteMutants {
                            failures: vec![
                                IncompleteMutant {
                                    cause: Box::new(ExecutionError::MissingOracleReceipt {
                                        id: first.clone(),
                                        source: io::Error::other("disk full"),
                                    }),
                                    id: first,
                                },
                                IncompleteMutant {
                                    cause: Box::new(ExecutionError::ActiveEditMismatch),
                                    id: second,
                                },
                            ],
                        };
                        assert_eq!(
                            batch.to_string(),
                            "incomplete mutants: mut-1: missing oracle receipt for mut-1: disk full; mut-2: active Rust edit does not match the selection"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod incomplete_mutant {
        mod fmt {
            mod display {
                mod fmt {
                    #![expect(
                        clippy::expect_used,
                        reason = "generated ASCII identifiers satisfy MutantId invariants"
                    )]
                    use crate::execution::error::{ExecutionError, IncompleteMutant};
                    use crate::mutation::MutantId;
                    use proptest::prelude::*;
                    use proptest::test_runner::Config;
                    use std::io;

                    proptest! {
                        #![proptest_config(Config::with_cases(32))]
                        #[test]
                        fn joins_ids_and_nested_cause_chains_for_single_and_batch_diagnostics(
                            first_raw in "[a-z][a-z0-9-]{0,10}",
                            second_raw in "[a-z][a-z0-9-]{0,10}",
                            first_detail in "[a-z0-9 ]{1,16}",
                            second_detail in "[a-z0-9 ]{1,16}",
                        ) {
                            let first_id = MutantId::try_new(first_raw.clone()).expect("valid id");
                            let second_id = MutantId::try_new(second_raw.clone()).expect("valid id");
                            let first_entry = IncompleteMutant {
                                cause: Box::new(ExecutionError::MissingOracleReceipt {
                                    id: first_id.clone(),
                                    source: io::Error::other(first_detail.clone()),
                                }),
                                id: first_id,
                            };
                            prop_assert_eq!(
                                first_entry.to_string(),
                                format!(
                                    "{first_raw}: missing oracle receipt for {first_raw}: {first_detail}"
                                )
                            );

                            let second_entry = IncompleteMutant {
                                cause: Box::new(ExecutionError::MissingOracleReceipt {
                                    id: second_id.clone(),
                                    source: io::Error::other(second_detail.clone()),
                                }),
                                id: second_id,
                            };
                            let batch = ExecutionError::IncompleteMutants {
                                failures: vec![first_entry, second_entry],
                            };
                            prop_assert_eq!(
                                batch.to_string(),
                                format!(
                                    "incomplete mutants: {first_raw}: missing oracle receipt for {first_raw}: {first_detail}; {second_raw}: missing oracle receipt for {second_raw}: {second_detail}"
                                )
                            );
                        }
                    }
                }
            }
        }
    }
}
