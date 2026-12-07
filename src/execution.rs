//! Execute one serial, in-place campaign with independent evidence for each mutant.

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
mod harness;
#[cfg(test)]
mod test_support;
mod verify;
pub use verify::verus_cargo_proxy;

use crate::artifacts;
use crate::checkout::{Edit, GitTreeId};
use crate::discovery::{Supervision, diagnostic, runner, write_config};
use crate::mutation::{Candidate, Challenge, MutantId, MutationCampaign};
use crate::{CheckEvidence, Journal};
use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use std::io::{Write, stdout};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::{env, fs};

/// Exit from a fully closed fork campaign.
const RUNNER_PASS: i32 = 0;
/// Exit when the native fork sees an unclosed mutant.
const RUNNER_FINDINGS: i32 = 1;
/// JSON protocol version understood by this adapter.
const REPORT_VERSION: u64 = 1;

/// Evidence returned for one restored mutant.
#[derive(Debug, Deserialize, Serialize)]
#[expect(
    clippy::exhaustive_structs,
    reason = "independent execution adapters return all evidence fields"
)]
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

/// Apply the complete selection serially under the checkout supervisor.
///
/// # Errors
/// Returns an error when source supervision, the native runner, or a candidate result is inconclusive. Observations already corroborated are retained.
#[inline]
pub fn run<Supervisor>(
    checkout: &Supervisor,
    cargo_target: &Path,
    output: &Path,
    selected: &[Challenge],
    observations: &mut Vec<Observation>,
) -> Result<()>
where
    Supervisor: Supervision,
{
    ensure!(!selected.is_empty(), "empty mutation selection");
    fs::create_dir_all(output)?;
    let directory = output.canonicalize()?;
    let campaign = Campaign {
        root: checkout.source_root().canonicalize()?,
        tree: checkout.source_tree().clone(),
        output: directory.clone(),
        selected: selected.to_owned(),
    };
    let journal = Journal::open(&directory, campaign.tree.as_inner())?;
    let mut edits = Vec::new();
    let config = write_config(&campaign.root, &directory)?;
    let mut command = runner(&campaign.root, "run", &config, env::var_os("RTI_MUTANTS"))?;
    let (resolved_target, target) =
        artifacts::cargo_target(&campaign.root, cargo_target).map_err(anyhow::Error::msg)?;
    journal.record(
        "cargo_target_selected",
        None,
        &json!({"configured":resolved_target,"effective":target}),
    )?;
    command
        .env("CARGO_TARGET_DIR", &target)
        .env("CARGO_BUILD_BUILD_DIR", &target)
        .env("RTI_RUN_DIR", &directory)
        .args(["--in-place", "--jobs", "1"]);
    for item in selected {
        let candidate = &item.candidate;
        candidate.validate().map_err(anyhow::Error::msg)?;
        ensure!(
            !directory
                .join(format!("{}.json", candidate.id))
                .try_exists()?,
            "stale receipt for {}",
            candidate.id
        );
        command.arg(format!("--mutant={}", candidate.id));
        edits.push(Edit {
            id: candidate.id.as_inner().clone(),
            path: candidate.file.clone(),
            start: candidate.start,
            end: candidate.end,
            original: candidate.original.as_bytes().to_vec(),
            replacement: candidate.replacement.as_bytes().to_vec(),
        });
    }
    fs::write(
        directory.join("campaign.json"),
        serde_json::to_vec(&campaign)?,
    )?;
    let report = checkout
        .invoke_mutator(&mut command, &edits)
        .map_err(anyhow::Error::msg)?;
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
) -> Result<()> {
    let summary: Value = serde_json::from_slice(&report.stdout)
        .with_context(|| format!("runner failed before completion: {}", diagnostic(report)))?;
    ensure!(
        matches!(report.status.code(), Some(RUNNER_PASS | RUNNER_FINDINGS))
            && summary.get("schema_version").and_then(Value::as_u64) == Some(REPORT_VERSION),
        "invalid runner report or exit: {}",
        diagnostic(report)
    );
    let mut pending: BTreeMap<_, _> = selected
        .iter()
        .map(|candidate| (candidate.candidate.id.as_inner().as_str(), candidate))
        .collect();
    ensure!(pending.len() == selected.len(), "duplicate challenge");
    let mut rows = Vec::new();
    let results = summary
        .get("results")
        .and_then(Value::as_array)
        .context("missing runner results")?;
    for row in results {
        let mutant = row.get("mutant").context("missing mutant ID")?;
        let id = mutant
            .get("id")
            .and_then(Value::as_str)
            .context("missing mutant ID")?;
        let item = pending
            .remove(id)
            .context("unexpected or duplicate runner result")?;
        let actual = serde_json::from_value::<Candidate>(mutant.clone())?;
        ensure!(
            serde_json::to_value(actual)? == serde_json::to_value(&item.candidate)?,
            "mutant definition changed for {id}"
        );
        rows.push((id, row));
    }
    ensure!(
        pending.is_empty(),
        "missing mutant results: {:?}",
        pending.keys()
    );
    // The external runner sees RTI's successful suite oracles as native survivors.
    // In this command mode it exits successfully only for an entirely proof-killed batch.
    let native_passed = rows
        .iter()
        .all(|&(_, row)| row.get("outcome").and_then(Value::as_str) == Some("killed-by-proof"));
    ensure!(
        report.status.success() == native_passed,
        "runner exit disagrees with reported mutation outcomes"
    );
    let mut errors = Vec::new();
    for (id, row) in rows {
        match corroborate(directory, id, row) {
            Ok(observation) => {
                journal.record(
                    "mutant_verdict",
                    Some(id),
                    &serde_json::to_value(&observation)?,
                )?;
                observations.push(observation);
            }
            Err(error) => errors.push(format!("{id}: {error:#}")),
        }
    }
    ensure!(
        errors.is_empty(),
        "incomplete mutants: {}",
        errors.join("; ")
    );
    Ok(())
}

/// Reconcile one restored mutant’s native result with the corresponding oracle evidence.
fn corroborate(directory: &Path, id: &str, row: &Value) -> Result<Observation> {
    let outcome = row
        .get("outcome")
        .and_then(Value::as_str)
        .context("missing runner outcome")?;
    ensure!(
        matches!(outcome, "survived" | "killed-by-proof"),
        "{id} incomplete: {outcome}, see {}",
        row.get("log").unwrap_or(&Value::Null)
    );
    let observation: Observation = serde_json::from_slice(
        &fs::read(directory.join(format!("{id}.json")))
            .with_context(|| format!("missing oracle receipt for {id}"))?,
    )?;
    ensure!(
        observation.id.as_inner() == id,
        "misattributed oracle receipt"
    );
    if observation.evidence == CheckEvidence::Proof {
        ensure!(
            outcome == "killed-by-proof"
                && row
                    .pointer("/kill/kind")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind != "other")
                && row
                    .pointer("/kill/line")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n > 0),
            "unlocated proof rejection for {id}"
        );
    } else {
        ensure!(outcome == "survived", "fork and oracle disagree on {id}");
    }
    Ok(observation)
}

/// Write an exclusive oracle result for the active mutant.
fn receipt(
    campaign: &Campaign,
    challenge: &Challenge,
    evidence: CheckEvidence,
    detail: Value,
) -> Result<()> {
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
) -> Result<Option<&'campaign Challenge>> {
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
        .context("missing mutation backup")?
        .as_bytes();
    let path = Path::new(
        backup
            .get("file")
            .and_then(Value::as_str)
            .context("missing backup filename")?,
    );
    let mut selected = campaign
        .selected
        .iter()
        .filter(|item| {
            let candidate = &item.candidate;
            candidate.package == package
                && candidate.campaign == MutationCampaign::Rust
                && path == candidate.file
        })
        .peekable();
    let selected_path = &selected
        .peek()
        .context("active Rust edit does not match the selection")?
        .candidate
        .file;
    let current = fs::read(campaign.root.join(selected_path))?;
    let mut matching = selected.filter(|item| {
        let candidate = &item.candidate;
        original.get(candidate.start..candidate.end) == Some(candidate.original.as_bytes())
            && original
                .get(..candidate.start)
                .zip(original.get(candidate.end..))
                .is_some_and(|(before, after)| {
                    current.iter().copied().eq(before
                        .iter()
                        .chain(candidate.replacement.as_bytes())
                        .chain(after)
                        .copied())
                })
    });
    let candidate = matching
        .next()
        .context("active Rust edit does not match the selection")?;
    ensure!(matching.next().is_none(), "ambiguous active Rust edit");
    Ok(Some(candidate))
}

/// Execute the baseline or mutant checks invoked by the mutation runner.
///
/// # Errors
/// Returns an error for a failed baseline, an incomplete operation or a Verus proof rejection.
#[inline]
pub fn oracle(context: &Path, phase: &str, key: &str) -> Result<()> {
    oracle_with(
        context,
        phase,
        key,
        Path::new("cargo"),
        Path::new("cargo-verus"),
        &mut stdout().lock(),
    )
}

/// Dispatch the fork callback against explicit Cargo and verifier executables.
fn oracle_with(
    context: &Path,
    phase: &str,
    key: &str,
    cargo: &Path,
    verifier: &Path,
    output: &mut impl Write,
) -> Result<()> {
    let campaign: Campaign = serde_json::from_slice(&fs::read(context.join("campaign.json"))?)?;
    let candidate = match phase {
        "baseline" => None,
        "mutant" => Some(
            campaign
                .selected
                .iter()
                .find(|candidate| candidate.candidate.id.as_inner() == key)
                .context("unexpected mutation ID")?,
        ),
        "auto" => auto_candidate(&campaign, key)?,
        _ => bail!("unknown oracle phase {phase}"),
    };
    let package = candidate.map_or(key, |item| item.candidate.package.as_str());
    let selected: Vec<_> = campaign
        .selected
        .iter()
        .filter(|item| item.candidate.package == package)
        .collect();
    ensure!(!selected.is_empty(), "unknown package {package}");
    let journal = Journal::open(context, campaign.tree.as_inner())?;
    let id = candidate.map(|item| item.candidate.id.as_inner().as_str());
    journal.record("oracle_started", id, &json!({"package":package}))?;
    let mut targets = BTreeSet::new();
    for item in candidate
        .into_iter()
        .chain(selected.iter().copied().filter(|_| candidate.is_none()))
    {
        if item.candidate.campaign == MutationCampaign::Exec
            && targets.insert((&item.target_kind, &item.target_name))
        {
            let scope =
                json!({"package":package,"target":item.target_name,"kind":item.target_kind});
            journal.record("verification_started", id, &scope)?;
            let checked = verify::target(&campaign, item, candidate.is_some(), verifier, output);
            let details =
                json!({"scope":scope,"error":checked.as_ref().err().map(ToString::to_string)});
            journal.record("verification_finished", id, &details)?;
            if checked? == verify::TargetOutcome::StructureRejected {
                return Ok(());
            }
        }
    }
    harness::check(cargo, &campaign, &selected, candidate, &journal)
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
    }
    mod oracle {
        //! Reconcile the live source and the active worker before assigning evidence.
        #[test]
        fn matches_active_callback() {
            super::super::test_support::callback("edge");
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
        }
    }
    mod oracle {
        //! Matching an ordinary mutation requires all the same facts across identifiers.
        proptest::proptest! {
            #![proptest_config(super::super::test_support::cases(3))]
            #[test] fn identifies_applied_mutation(name in "[a-z][a-z0-9]{0,8}"){super::super::test_support::callback(&name);}
        }
    }
}
