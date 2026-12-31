//! Execute one serial or bounded parallel mutation campaign with independent evidence per mutant.

#![expect(
    clippy::question_mark_used,
    reason = "propagate failed process, file and evidence operations to the run boundary"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "keep each stage of the protocol and its records together"
)]
#![expect(
    clippy::single_call_fn,
    reason = "isolate each Cargo, verifier and test harness operation"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "these operating-system adapters use the standard library"
)]
#![expect(
    clippy::self_named_module_files,
    reason = "keep the execution entry point adjacent to the other CLI modules"
)]
#![expect(
    clippy::pub_use,
    reason = "expose the required verifier process entry point"
)]

mod compiler;
mod error;
mod harness;
mod parallel;
#[cfg(test)]
mod test_support;
mod verify;
pub use error::{ExecutionError, IncompleteMutant};
pub(crate) use harness::{
    ArtifactPackageIdError, LibtestStatus, SubprocessError, has_result, output_checked,
    parse_optional_package_id, result_body,
};
pub use harness::{PackageId, PackageIdError};
pub use parallel::{ParallelBudget, Schedule, parallel_coordinator};
pub use verify::verus_cargo_proxy;

use crate::artifacts;
use crate::checkout::{Edit, GitTreeId};
use crate::discovery::{OraclePhase, RunnerAction, Supervision, diagnostic, runner, write_config};
use crate::mutation::{Candidate, Challenge, MutantId, MutationCampaign};
use crate::workspace::PackageName;
use crate::{CheckEvidence, Journal, JournalEvent};
use core::num::NonZeroUsize;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use std::io::{Write, stdout};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::{env, fs};

/// Exit from a fully closed fork campaign.
const RUNNER_PASS: i32 = 0;
/// Exit when the native fork sees an unclosed mutant.
const RUNNER_FINDINGS: i32 = 1;
/// JSON protocol version understood by this adapter.
const REPORT_VERSION: u64 = 1;

/// Parsed `__oracle` callback payload pairing each phase with its domain key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OracleRequest {
    /// Resolve the active ordinary Rust mutation in `package`.
    Auto(PackageName),
    /// Verify the unmutated baseline for `package`.
    Baseline(PackageName),
    /// Verify one explicitly named mutant identifier.
    Mutant(MutantId),
    /// Resolve the active ordinary Rust mutation in a worker sandbox or verify the worker baseline.
    WorkerAuto(PackageName),
    /// Verify the unmutated baseline inside a worker sandbox for `package`.
    WorkerBaseline(PackageName),
    /// Verify one explicitly named mutant identifier inside a worker sandbox.
    WorkerMutant(MutantId),
}

impl OracleRequest {
    /// Parse raw `__oracle` CLI phase and key strings into a typed request.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutionError::UnknownOraclePhase`] for an unrecognized phase,
    /// [`ExecutionError::UnknownPackage`] for an invalid package name, or
    /// [`ExecutionError::UnexpectedMutationId`] for an invalid mutant identifier.
    #[inline]
    pub fn parse(phase: &str, key: &str) -> Result<Self, ExecutionError> {
        let parse_pkg = |constructor: fn(PackageName) -> Self| {
            PackageName::try_new(key.to_owned())
                .map(constructor)
                .map_err(|_err| ExecutionError::UnknownPackage {
                    package: key.to_owned(),
                })
        };
        let parse_mutant = |constructor: fn(MutantId) -> Self| {
            MutantId::try_new(key.to_owned())
                .map(constructor)
                .map_err(|_err| ExecutionError::UnexpectedMutationId)
        };
        match OraclePhase::parse(phase).map_err(|_err| ExecutionError::UnknownOraclePhase {
            phase: phase.to_owned(),
        })? {
            OraclePhase::Auto => parse_pkg(Self::Auto),
            OraclePhase::Baseline => parse_pkg(Self::Baseline),
            OraclePhase::Mutant => parse_mutant(Self::Mutant),
            OraclePhase::WorkerAuto => parse_pkg(Self::WorkerAuto),
            OraclePhase::WorkerBaseline => parse_pkg(Self::WorkerBaseline),
            OraclePhase::WorkerMutant => parse_mutant(Self::WorkerMutant),
        }
    }
}

/// Evidence returned for one restored mutant.
#[derive(Debug, Deserialize, Serialize)]
pub struct Observation {
    /// Identifier of the mutation that actually ran.
    pub id: MutantId,
    /// Reason to close the mutant or keep it open.
    pub evidence: CheckEvidence,
    /// Verifier diagnostic, suite witnesses or lint evidence.
    pub detail: Value,
}

/// Immutable context supplied to each child oracle.
#[derive(Deserialize, Serialize)]
struct Campaign {
    /// Workspace root used to resolve build inputs on the original.
    root: PathBuf,
    /// Git tree recording the working-source bytes when this campaign began.
    tree: GitTreeId,
    /// Directory reserved for this run.
    output: PathBuf,
    /// Complete set of selected substitutions.
    selected: Vec<Challenge>,
}

/// Resolve the effective serial or parallel schedule for `campaign`, recording any compatibility fallback.
fn resolve_schedule(
    campaign: &Campaign,
    effective_target: &Path,
    jobs: Option<NonZeroUsize>,
    journal: &Journal,
) -> Result<Schedule, ExecutionError> {
    match Schedule::from_jobs(jobs, campaign.selected.len()) {
        Schedule::Parallel(budget) => {
            if let Some(reason) = parallel::compatibility_fallback(
                &campaign.root,
                &campaign.tree,
                effective_target,
                Path::new("cargo"),
            )? {
                journal.record(&JournalEvent::activity(
                    "parallel_fallback_serial",
                    None,
                    json!({"reason": reason.as_str()}),
                )?)?;
                Ok(Schedule::Serial {
                    verus_threads: Some(budget.jobs()),
                })
            } else {
                Ok(Schedule::Parallel(budget))
            }
        }
        Schedule::Serial { verus_threads } => Ok(Schedule::Serial { verus_threads }),
    }
}

/// Apply the complete selection serially or across bounded isolated parallel workers under the checkout supervisor.
///
/// # Errors
///
/// Returns [`ExecutionError`] when source supervision, the native runner, or a candidate result is inconclusive. Observations already corroborated are retained.
#[inline]
pub fn run<Supervisor>(
    checkout: &Supervisor,
    cargo_target: &Path,
    output: &Path,
    selected: &[Challenge],
    jobs: Option<NonZeroUsize>,
    observations: &mut Vec<Observation>,
) -> Result<(), ExecutionError>
where
    Supervisor: Supervision,
{
    if selected.is_empty() {
        return Err(ExecutionError::EmptySelection);
    }
    fs::create_dir_all(output)?;
    let directory = output.canonicalize()?;
    let campaign = Campaign {
        root: checkout.source_root().canonicalize()?,
        tree: checkout.source_tree().clone(),
        output: directory.clone(),
        selected: selected.to_owned(),
    };
    let journal = Journal::open(&directory, &campaign.tree)?;
    for item in selected {
        if directory
            .join(format!("{}.json", item.candidate.id))
            .try_exists()?
        {
            return Err(ExecutionError::StaleReceipt {
                id: item.candidate.id.clone(),
            });
        }
    }
    let target_dirs = artifacts::cargo_target(&campaign.root, cargo_target)?;
    journal.record(&JournalEvent::activity(
        "cargo_target_selected",
        None,
        json!({
            "configured": target_dirs.configured(),
            "effective": target_dirs.effective(),
        }),
    )?)?;
    let schedule = resolve_schedule(&campaign, target_dirs.effective(), jobs, &journal)?;
    fs::write(
        directory.join("campaign.json"),
        serde_json::to_vec(&campaign)?,
    )?;
    let report = match schedule {
        Schedule::Serial { verus_threads } => {
            let config = write_config(&campaign.root, &directory)?;
            let mut command = runner(
                &campaign.root,
                RunnerAction::Run,
                &config,
                env::var_os("RTI_MUTANTS"),
                verus_threads,
            )?;
            command
                .env("CARGO_TARGET_DIR", target_dirs.effective())
                .env("CARGO_BUILD_BUILD_DIR", target_dirs.effective())
                .env("RTI_RUN_DIR", &directory)
                .args(["--in-place", "--jobs", "1"]);
            let mut edits = Vec::with_capacity(selected.len());
            for item in selected {
                let candidate = &item.candidate;
                command.arg(format!("--mutant={}", candidate.id));
                edits.push(Edit {
                    id: candidate.id.clone(),
                    path: candidate.file.clone(),
                    substitution: Arc::clone(&candidate.substitution),
                });
            }
            checkout.invoke_mutator(&mut command, &edits)?
        }
        Schedule::Parallel(budget) => {
            parallel::ParallelPlan::write(
                &directory,
                budget,
                selected.len(),
                target_dirs.effective().to_path_buf(),
            )?;
            journal.record(&JournalEvent::activity(
                "parallel_plan_selected",
                None,
                json!({
                    "jobs": budget.jobs().get(),
                    "workers": budget.workers().get(),
                    "verus_threads": budget.verus_threads().get(),
                }),
            )?)?;
            let mut command = Command::new(env::current_exe()?);
            command
                .current_dir(&campaign.root)
                .args(["__parallel"])
                .arg(&directory)
                .env("CARGO_TARGET_DIR", target_dirs.effective())
                .env("CARGO_BUILD_BUILD_DIR", target_dirs.effective())
                .env("RTI_RUN_DIR", &directory)
                .env("RTI_VERUS_THREADS", budget.jobs().to_string());
            checkout.invoke_mutator(&mut command, &[])?
        }
    };
    fs::write(directory.join("runner.stdout"), &report.stdout)?;
    fs::write(directory.join("runner.stderr"), &report.stderr)?;
    validate_report(&report, &directory, selected, &journal, observations)
}

/// Compare each observed candidate and verdict with the immutable selection.
fn validate_report(
    report: &Output,
    directory: &Path,
    selected: &[Challenge],
    journal: &Journal,
    observations: &mut Vec<Observation>,
) -> Result<(), ExecutionError> {
    let summary: Value = serde_json::from_slice(&report.stdout).map_err(|source| {
        ExecutionError::RunnerReportParse {
            diagnostic: diagnostic(report),
            source,
        }
    })?;
    if !(matches!(report.status.code(), Some(RUNNER_PASS | RUNNER_FINDINGS))
        && summary.get("schema_version").and_then(Value::as_u64) == Some(REPORT_VERSION))
    {
        return Err(ExecutionError::InvalidRunnerReport {
            diagnostic: diagnostic(report),
        });
    }
    let mut pending: BTreeMap<&MutantId, &Challenge> = selected
        .iter()
        .map(|candidate| (&candidate.candidate.id, candidate))
        .collect();
    if pending.len() != selected.len() {
        return Err(ExecutionError::DuplicateChallenge);
    }
    let mut rows = Vec::new();
    let results = summary
        .get("results")
        .and_then(Value::as_array)
        .ok_or(ExecutionError::MissingRunnerResults)?;
    for row in results {
        let mutant = row.get("mutant").ok_or(ExecutionError::MissingMutantId)?;
        let raw_id = mutant
            .get("id")
            .and_then(Value::as_str)
            .ok_or(ExecutionError::MissingMutantId)?;
        let item = MutantId::try_new(raw_id.to_owned())
            .ok()
            .and_then(|id| pending.remove(&id))
            .ok_or(ExecutionError::UnexpectedOrDuplicateResult)?;
        let actual = serde_json::from_value::<Candidate>(mutant.clone())?;
        if actual != item.candidate {
            return Err(ExecutionError::MutantDefinitionChanged {
                id: item.candidate.id.clone(),
            });
        }
        rows.push((&item.candidate.id, row));
    }
    if !pending.is_empty() {
        return Err(ExecutionError::MissingMutantResults {
            ids: pending
                .into_values()
                .map(|item| item.candidate.id.clone())
                .collect(),
        });
    }
    // The external runner sees RTI's successful suite oracles as native survivors.
    // In this command mode it exits successfully only for an entirely proof-killed batch.
    let native_passed = rows
        .iter()
        .all(|&(_, row)| row.get("outcome").and_then(Value::as_str) == Some("killed-by-proof"));
    if report.status.success() != native_passed {
        return Err(ExecutionError::RunnerExitDisagrees);
    }
    let mut failures = Vec::new();
    for (id, row) in rows {
        match corroborate(directory, id, row) {
            Ok(observation) => {
                journal.record(&JournalEvent::MutantVerdict {
                    details: serde_json::to_value(&observation)?,
                    mutant: id.clone(),
                })?;
                observations.push(observation);
            }
            Err(error) => failures.push(IncompleteMutant {
                cause: Box::new(error),
                id: id.clone(),
            }),
        }
    }
    if !failures.is_empty() {
        return Err(ExecutionError::IncompleteMutants { failures });
    }
    Ok(())
}

/// Reconcile one restored mutant’s native result with the corresponding oracle evidence.
fn corroborate(
    directory: &Path,
    id: &MutantId,
    row: &Value,
) -> Result<Observation, ExecutionError> {
    let outcome = row
        .get("outcome")
        .and_then(Value::as_str)
        .ok_or(ExecutionError::MissingRunnerOutcome)?;
    if !matches!(outcome, "survived" | "killed-by-proof") {
        return Err(ExecutionError::MutantIncomplete {
            id: id.clone(),
            outcome: outcome.to_owned(),
            log: row.get("log").cloned().unwrap_or(Value::Null),
        });
    }
    let receipt_bytes = fs::read(directory.join(format!("{id}.json"))).map_err(|source| {
        ExecutionError::MissingOracleReceipt {
            id: id.clone(),
            source,
        }
    })?;
    let observation: Observation = serde_json::from_slice(&receipt_bytes)?;
    if &observation.id != id {
        return Err(ExecutionError::MisattributedOracleReceipt);
    }
    if observation.evidence == CheckEvidence::Proof {
        if !(outcome == "killed-by-proof"
            && row
                .pointer("/kill/kind")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind != "other")
            && row
                .pointer("/kill/line")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0))
        {
            return Err(ExecutionError::UnlocatedProofRejection { id: id.clone() });
        }
    } else if outcome != "survived" {
        return Err(ExecutionError::ForkAndOracleDisagree { id: id.clone() });
    } else {
        // Non-proof receipts corroborate against native `survived` outcomes.
    }
    Ok(observation)
}

/// Write an exclusive oracle result for the active mutant.
fn receipt(
    campaign: &Campaign,
    challenge: &Challenge,
    evidence: CheckEvidence,
    detail: Value,
) -> Result<(), ExecutionError> {
    let id = &challenge.candidate.id;
    let file = fs::File::create_new(campaign.output.join(format!("{id}.json")))?;
    serde_json::to_writer(
        file,
        &Observation {
            id: id.clone(),
            evidence,
            detail,
        },
    )?;
    Ok(())
}

/// Identify an ordinary Rust callback by comparing the live edit with the recovery record.
fn auto_candidate<'campaign>(
    campaign: &'campaign Campaign,
    package: &str,
) -> Result<Option<&'campaign Challenge>, ExecutionError> {
    let recovery = campaign
        .root
        .join("target/verus-mutants/in-place-original.json");
    if !recovery.try_exists()? {
        return Ok(None);
    }
    let backup: Value = serde_json::from_slice(&fs::read(recovery)?)?;
    let original = backup
        .get("original")
        .and_then(Value::as_str)
        .ok_or(ExecutionError::MissingMutationBackup)?
        .as_bytes();
    let path = Path::new(
        backup
            .get("file")
            .and_then(Value::as_str)
            .ok_or(ExecutionError::MissingBackupFilename)?,
    );
    let mut selected = campaign
        .selected
        .iter()
        .filter(|item| {
            let candidate = &item.candidate;
            candidate.package.as_inner() == package
                && candidate.campaign == MutationCampaign::Rust
                && path == candidate.file.as_path()
        })
        .peekable();
    let selected_path = &selected
        .peek()
        .ok_or(ExecutionError::ActiveEditMismatch)?
        .candidate
        .file;
    let current = fs::read(campaign.root.join(selected_path))?;
    let mut matching = selected.filter(|item| {
        let substitution = &item.candidate.substitution;
        let span = substitution.span();
        original.get(span.range()) == Some(substitution.original().as_bytes())
            && original
                .get(..*span.start())
                .zip(original.get(*span.end()..))
                .is_some_and(|(before, after)| {
                    current.iter().copied().eq(before
                        .iter()
                        .chain(substitution.replacement().as_bytes())
                        .chain(after)
                        .copied())
                })
    });
    let candidate = matching.next().ok_or(ExecutionError::ActiveEditMismatch)?;
    if matching.next().is_some() {
        return Err(ExecutionError::AmbiguousActiveEdit);
    }
    Ok(Some(candidate))
}

/// Execute the baseline or mutant checks invoked by the mutation runner.
///
/// # Errors
///
/// Returns [`ExecutionError`] for a failed baseline, an incomplete operation, or a Verus proof rejection.
#[inline]
pub fn oracle(context: &Path, request: &OracleRequest) -> Result<(), ExecutionError> {
    oracle_with(
        context,
        request,
        Path::new("cargo"),
        Path::new("cargo-verus"),
        None,
        &mut stdout().lock(),
    )
}

/// Resolved action dispatched by [`oracle_with`], separating live baseline, worker baseline, and mutant evaluation.
enum OracleAction<'campaign> {
    /// Full unmutated baseline inside the live checkout.
    FullBaseline {
        /// Selected Cargo package name.
        package: &'campaign str,
    },
    /// Evaluation of one active mutant challenge.
    Mutant {
        /// Active challenge being evaluated.
        candidate: &'campaign Challenge,
        /// Selected Cargo package name.
        package: &'campaign str,
        /// Whether libtest suite execution must hold `suite-exec.lock`.
        suites: harness::SuiteExecution,
    },
    /// Unmutated baseline verification inside an isolated worker clone.
    WorkerBaseline {
        /// Selected Cargo package name.
        package: &'campaign str,
    },
}

impl<'campaign> OracleAction<'campaign> {
    /// Resolve one parsed [`OracleRequest`] against `campaign` into a concrete execution action.
    fn resolve(
        campaign: &'campaign Campaign,
        request: &'campaign OracleRequest,
    ) -> Result<Self, ExecutionError> {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow parsed request payload cleanly without ref patterns"
        )]
        match request {
            OracleRequest::Baseline(package) => Ok(Self::FullBaseline {
                package: package.as_str(),
            }),
            OracleRequest::WorkerBaseline(package) => Ok(Self::WorkerBaseline {
                package: package.as_str(),
            }),
            OracleRequest::Mutant(id) | OracleRequest::WorkerMutant(id) => {
                let found = campaign
                    .selected
                    .iter()
                    .find(|candidate| candidate.candidate.id == *id)
                    .ok_or(ExecutionError::UnexpectedMutationId)?;
                let suites = if matches!(request, OracleRequest::WorkerMutant(_)) {
                    harness::SuiteExecution::Serialized
                } else {
                    harness::SuiteExecution::Direct
                };
                Ok(Self::Mutant {
                    candidate: found,
                    package: found.candidate.package.as_str(),
                    suites,
                })
            }
            OracleRequest::Auto(package) => Ok(auto_candidate(campaign, package.as_str())?
                .map_or_else(
                    || Self::FullBaseline {
                        package: package.as_str(),
                    },
                    |found| Self::Mutant {
                        candidate: found,
                        package: found.candidate.package.as_str(),
                        suites: harness::SuiteExecution::Direct,
                    },
                )),
            OracleRequest::WorkerAuto(package) => Ok(auto_candidate(campaign, package.as_str())?
                .map_or_else(
                    || Self::WorkerBaseline {
                        package: package.as_str(),
                    },
                    |found| Self::Mutant {
                        candidate: found,
                        package: found.candidate.package.as_str(),
                        suites: harness::SuiteExecution::Serialized,
                    },
                )),
        }
    }
}

/// Dispatch the fork callback against explicit Cargo and verifier executables.
fn oracle_with(
    context: &Path,
    request: &OracleRequest,
    cargo: &Path,
    verifier: &Path,
    verus_threads_override: Option<NonZeroUsize>,
    output: &mut impl Write,
) -> Result<(), ExecutionError> {
    let campaign: Campaign = serde_json::from_slice(&fs::read(context.join("campaign.json"))?)?;
    let (candidate, package, verify_role, check_mode) =
        match OracleAction::resolve(&campaign, request)? {
            OracleAction::FullBaseline { package } => (
                None,
                package,
                verify::VerificationRole::Baseline,
                harness::CheckMode::FullBaseline,
            ),
            OracleAction::WorkerBaseline { package } => (
                None,
                package,
                verify::VerificationRole::WorkerBaseline,
                harness::CheckMode::WorkerBaseline,
            ),
            OracleAction::Mutant {
                candidate,
                package,
                suites,
            } => (
                Some(candidate),
                package,
                verify::VerificationRole::Mutant,
                harness::CheckMode::Mutant {
                    item: candidate,
                    suites,
                },
            ),
        };
    let selected: Vec<_> = campaign
        .selected
        .iter()
        .filter(|item| item.candidate.package.as_inner() == package)
        .collect();
    if selected.is_empty() {
        return Err(ExecutionError::UnknownPackage {
            package: package.to_owned(),
        });
    }
    let journal = Journal::open(&campaign.output, &campaign.tree)?;
    let id = candidate.map(|item| &item.candidate.id);
    journal.record(&JournalEvent::activity(
        "oracle_started",
        id,
        json!({"package":package}),
    )?)?;
    let mut targets = BTreeSet::new();
    for item in candidate
        .into_iter()
        .chain(selected.iter().copied().filter(|_| candidate.is_none()))
    {
        if item.candidate.campaign == MutationCampaign::Exec
            && item.verus_verified
            && targets.insert((&item.target_kind, &item.target_name))
        {
            let scope =
                json!({"package":package,"target":item.target_name,"kind":item.target_kind});
            journal.record(&JournalEvent::activity(
                "verification_started",
                id,
                scope.clone(),
            )?)?;
            let checked = verify::target(
                &campaign,
                item,
                verify_role,
                verifier,
                verus_threads_override,
                &journal,
                output,
            );
            let details =
                json!({"scope":scope,"error":checked.as_ref().err().map(ToString::to_string)});
            journal.record(&JournalEvent::activity(
                "verification_finished",
                id,
                details,
            )?)?;
            if checked? == verify::TargetOutcome::StructureRejected {
                return Ok(());
            }
        }
    }
    harness::check(cargo, &campaign, &selected, check_mode, &journal)
}

#[cfg(test)]
mod tests {
    //! Deterministic execution boundary scenarios.

    mod run {
        //! Require a verified native response and receipt for each requested mutation.
        #[test]
        fn validates_each_result() {
            super::super::test_support::results("help");
        }
        #[test]
        fn dispatches_parallel_workers_and_falls_back_when_incompatible() {
            super::super::test_support::parallel_dispatch_results("par");
        }
        #[test]
        fn rejects_empty_stale_duplicate_malformed_and_misattributed_runs() {
            super::super::test_support::error_boundary_cases();
        }
    }

    mod oracle {
        //! Reconcile the live source and the active worker before assigning evidence.
        #[test]
        fn matches_active_callback() {
            super::super::test_support::callback("edge");
        }
    }

    mod execution_error {
        //! Verify contextual source formatting without duplicating underlying messages.
        #[test]
        #[expect(
            clippy::expect_used,
            reason = "literal fixture values and controlled errors must succeed"
        )]
        fn displays_context_and_source_chain_without_duplication() {
            use super::super::{ExecutionError, IncompleteMutant, PackageId};
            use crate::mutation::MutantId;
            use core::error::Error as _;
            use std::io;

            let id = MutantId::try_new(String::from("M1")).expect("valid fixture mutant ID");
            let missing = ExecutionError::MissingOracleReceipt {
                id: id.clone(),
                source: io::Error::new(io::ErrorKind::NotFound, "receipt absent"),
            };
            assert_eq!(missing.to_string(), "missing oracle receipt for M1");
            assert!(missing.source().is_some());
            assert_eq!(
                crate::format_error_chain(&missing),
                "missing oracle receipt for M1: receipt absent"
            );

            let parse_source = serde_json::from_slice::<serde_json::Value>(b"{bad")
                .expect_err("malformed JSON must fail");
            let parse_err = ExecutionError::RunnerReportParse {
                diagnostic: String::from("exit status: 1"),
                source: parse_source,
            };
            assert_eq!(
                parse_err.to_string(),
                "runner failed before completion: exit status: 1"
            );
            assert!(parse_err.source().is_some());
            assert_eq!(
                crate::format_error_chain(&parse_err)
                    .matches("runner failed before completion")
                    .count(),
                1
            );

            let empty_pkg = ExecutionError::EmptyPackageId {
                source: PackageId::try_new(String::new()).expect_err("empty package ID"),
            };
            assert_eq!(
                crate::format_error_chain(&empty_pkg),
                "Cargo returned an empty package ID: string must not be empty"
            );
            assert_eq!(
                ExecutionError::LintCapChangedInventory { external: true }.to_string(),
                "root lint cap changed the original external test inventory"
            );
            assert_eq!(
                ExecutionError::LintCapChangedInventory { external: false }.to_string(),
                "root lint cap changed the original test inventory"
            );
            assert_eq!(
                ExecutionError::MissingMutantResults {
                    ids: vec![id.clone()],
                }
                .to_string(),
                r#"missing mutant results: ["M1"]"#
            );
            let aggregated = ExecutionError::IncompleteMutants {
                failures: vec![IncompleteMutant {
                    cause: Box::new(missing),
                    id,
                }],
            };
            assert_eq!(
                aggregated.to_string(),
                "incomplete mutants: M1: missing oracle receipt for M1: receipt absent"
            );
        }
    }

    mod oracle_request {
        //! Boundary unit tests for `OracleRequest` parsing.

        mod parse {
            #![expect(
                clippy::expect_used,
                reason = "fixture keys are valid domain identifiers or expected errors"
            )]
            use super::super::super::{ExecutionError, OracleRequest};
            use crate::mutation::MutantId;
            use crate::workspace::PackageName;

            #[test]
            fn parses_each_phase_and_rejects_unknown_phase_or_invalid_key() {
                let pkg = PackageName::try_new(String::from("demo")).expect("package");
                let mutant = MutantId::try_new(String::from("M-1")).expect("mutant");
                for (phase, expected) in [
                    ("auto", OracleRequest::Auto(pkg.clone())),
                    ("baseline", OracleRequest::Baseline(pkg.clone())),
                    ("worker-auto", OracleRequest::WorkerAuto(pkg.clone())),
                    ("worker-baseline", OracleRequest::WorkerBaseline(pkg)),
                ] {
                    assert_eq!(OracleRequest::parse(phase, "demo").expect(phase), expected);
                }
                for (phase, expected) in [
                    ("mutant", OracleRequest::Mutant(mutant.clone())),
                    ("worker-mutant", OracleRequest::WorkerMutant(mutant)),
                ] {
                    assert_eq!(OracleRequest::parse(phase, "M-1").expect(phase), expected);
                }
                assert!(matches!(
                    OracleRequest::parse("unknown", "demo").expect_err("unknown phase"),
                    ExecutionError::UnknownOraclePhase { phase } if phase == "unknown"
                ));
                for (phase, bad) in [
                    ("auto", ""),
                    ("baseline", "bad/pkg"),
                    ("worker-auto", "bad/pkg"),
                    ("worker-baseline", "bad/pkg"),
                ] {
                    assert!(matches!(
                        OracleRequest::parse(phase, bad).expect_err("invalid package"),
                        ExecutionError::UnknownPackage { package } if package == bad
                    ));
                }
                for phase in ["mutant", "worker-mutant"] {
                    assert!(matches!(
                        OracleRequest::parse(phase, "bad/id").expect_err("invalid mutant"),
                        ExecutionError::UnexpectedMutationId
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    //! Stable properties of dynamically generated mutation identities.

    mod run {
        //! Verdict attribution depends on the selected mutation identity.
        proptest::proptest! {
            #![proptest_config(super::super::test_support::cases(3))]
            #[test] fn validates_reports(name in "[a-z][a-z0-9]{0,8}"){super::super::test_support::results(&name);}
            #[test] fn dispatches_parallel_campaigns(name in "[a-z][a-z0-9]{0,8}"){super::super::test_support::parallel_dispatch_results(&name);}
        }
    }

    mod oracle {
        //! Matching an ordinary mutation requires all the same facts across identifiers.
        proptest::proptest! {
            #![proptest_config(super::super::test_support::cases(3))]
            #[test] fn identifies_applied_mutation(name in "[a-z][a-z0-9]{0,8}"){super::super::test_support::callback(&name);}
        }
    }

    mod oracle_request {
        //! Property tests for `OracleRequest` parsing.

        mod parse {
            #![expect(
                clippy::expect_used,
                reason = "generated identifiers satisfy domain regexes"
            )]
            use super::super::super::{ExecutionError, OraclePhase, OracleRequest};
            use crate::mutation::MutantId;
            use crate::workspace::PackageName;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(super::super::super::test_support::cases(32))]
                #[test]
                fn round_trips_valid_requests_and_rejects_invalid_phases_or_keys(
                    pkg in "[a-z][a-z0-9_-]{0,12}",
                    mutant in "[A-Za-z0-9-]{1,12}",
                    bad_phase in "other_[a-z]{1,8}",
                    bad_key in "[a-z]{1,6}/[a-z]{1,6}",
                ) {
                    let expected_pkg = PackageName::try_new(pkg.clone()).expect("package");
                    let expected_mutant = MutantId::try_new(mutant.clone()).expect("mutant");
                    prop_assert_eq!(
                        OracleRequest::parse(OraclePhase::Auto.as_str(), &pkg).expect("auto"),
                        OracleRequest::Auto(expected_pkg.clone())
                    );
                    prop_assert_eq!(
                        OracleRequest::parse(OraclePhase::Baseline.as_str(), &pkg)
                            .expect("baseline"),
                        OracleRequest::Baseline(expected_pkg.clone())
                    );
                    prop_assert_eq!(
                        OracleRequest::parse(OraclePhase::WorkerAuto.as_str(), &pkg)
                            .expect("worker-auto"),
                        OracleRequest::WorkerAuto(expected_pkg.clone())
                    );
                    prop_assert_eq!(
                        OracleRequest::parse(OraclePhase::WorkerBaseline.as_str(), &pkg)
                            .expect("worker-baseline"),
                        OracleRequest::WorkerBaseline(expected_pkg)
                    );
                    prop_assert_eq!(
                        OracleRequest::parse(OraclePhase::Mutant.as_str(), &mutant)
                            .expect("mutant"),
                        OracleRequest::Mutant(expected_mutant.clone())
                    );
                    prop_assert_eq!(
                        OracleRequest::parse(OraclePhase::WorkerMutant.as_str(), &mutant)
                            .expect("worker-mutant"),
                        OracleRequest::WorkerMutant(expected_mutant)
                    );
                    let phase_err = matches!(
                        OracleRequest::parse(&bad_phase, &pkg),
                        Err(ExecutionError::UnknownOraclePhase { phase }) if phase == bad_phase
                    );
                    prop_assert!(phase_err);
                    for pkg_phase in ["auto", "baseline", "worker-auto", "worker-baseline"] {
                        let pkg_err = matches!(
                            OracleRequest::parse(pkg_phase, &bad_key),
                            Err(ExecutionError::UnknownPackage { package }) if package == bad_key
                        );
                        prop_assert!(pkg_err);
                    }
                    for mutant_phase in ["mutant", "worker-mutant"] {
                        let mutant_err = matches!(
                            OracleRequest::parse(mutant_phase, &bad_key),
                            Err(ExecutionError::UnexpectedMutationId)
                        );
                        prop_assert!(mutant_err);
                    }
                }
            }
        }
    }
}
