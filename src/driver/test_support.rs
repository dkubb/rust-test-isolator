//! Exercise the public foreground command on an independent dirty Git checkout.

#![expect(
    clippy::pattern_type_mismatch,
    reason = "borrow exactly one owner, challenge or observation from a slice"
)]

use super::{Candidate, Challenge, Checkout, Journal, Observation, Verification, run};
use crate::mutation::{MutantId, MutationCampaign};
use crate::workspace::{SourcePath, TargetKind};
use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};
use anyhow::{Context as _, Result, ensure};
use core::str;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

/// Run a setup command and surface its diagnostic in the test failure.
fn command(root: &Path, program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(root)
        .output()?;
    ensure!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Return one selected mutation and four controls outside the selected scope.
fn inventory(checkout: &Checkout) -> Result<Vec<Candidate>> {
    let root = checkout.root();
    let source = fs::read_to_string(root.join("src/lib.rs"))?;
    let (start, matched) = source
        .match_indices('>')
        .next()
        .context("missing comparison")?;
    let end = start
        .checked_add(matched.len())
        .context("invalid comparison span")?;
    let candidate = Candidate {
        id: MutantId::try_new("selected".to_owned())?,
        campaign: MutationCampaign::Rust,
        package: "trial".to_owned(),
        file: SourcePath::try_new("src/lib.rs".to_owned())?,
        function: None,
        start,
        end,
        original: ">".to_owned(),
        replacement: ">=".to_owned(),
    };
    let outside = source.find("true").context("missing second function")?;
    Ok(vec![
        Candidate {
            id: MutantId::try_new("other-function".to_owned())?,
            original: "true".into(),
            replacement: "false".into(),
            start: outside,
            end: outside
                .checked_add("true".len())
                .context("invalid second function span")?,
            ..candidate.clone()
        },
        Candidate {
            id: MutantId::try_new("other-package".to_owned())?,
            package: "another".into(),
            ..candidate.clone()
        },
        Candidate {
            id: MutantId::try_new("other-generator".to_owned())?,
            campaign: MutationCampaign::Exec,
            ..candidate.clone()
        },
        Candidate {
            id: MutantId::try_new("other-file".to_owned())?,
            file: SourcePath::try_new("src/other.rs".to_owned())?,
            ..candidate.clone()
        },
        candidate,
    ])
}

/// Check what the foreground command chose and deliver the two suites' evidence.
fn evaluate(
    checkout: &Checkout,
    cargo_target: &Path,
    output: &Path,
    selected: &[Challenge],
    observations: &mut Vec<Observation>,
) -> Result<()> {
    ensure!(
        cargo_target.is_absolute(),
        "expected an absolute Cargo target directory"
    );
    let [item] = selected else {
        anyhow::bail!("incorrect selected mutations")
    };
    ensure!(
        item.candidate.id.as_inner() == "selected"
            && item.target_kind == TargetKind::Lib
            && item.target_name == "trial"
    );
    let expected = fs::read_to_string(checkout.root().join("expected"))?;
    let (name, status) = expected
        .split_once(' ')
        .context("missing expected test scope")?;
    ensure!(
        item.unit_prefixes == [format!("tests::{name}::")]
            && item.property_prefixes == [format!("proptests::{name}::")],
        "unexpected suites: {:?} / {:?}",
        item.unit_prefixes,
        item.property_prefixes
    );
    let property = if status == "passed" {
        PropertyOutcome::Killed
    } else {
        PropertyOutcome::Survived
    };
    let evidence = if status == "lint" {
        CheckEvidence::EquivalentByLint
    } else {
        CheckEvidence::Suites(UnitOutcome::Killed, property)
    };
    let result = Observation {
        id: item.candidate.id.clone(),
        evidence,
        detail: json!({"unit":"boundary","property":"generated"}),
    };
    let journal = Journal::open(output, checkout.tree().as_inner())?;
    journal.record("restored", Some(result.id.as_inner()), &Value::Null)?;
    journal.record(
        "mutant_verdict",
        Some(result.id.as_inner()),
        &serde_json::to_value(&result)?,
    )?;
    observations.push(result);
    Ok(())
}

/// Observe a completed explicit campaign on a clean tree, and clear diagnostics for unknown names.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn named_request(name: &str, closed: bool) -> Result<()> {
    use super::{Request, verify};
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    let file = "src/lib.rs";
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join(file),
        format!("pub fn {name}(x:u8)->bool{{x > 3}} pub fn other()->bool{{true}}\n"),
    )?;
    fs::write(
        root.join("expected"),
        format!("{name} {}", if closed { "passed" } else { "survived" }),
    )?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "original")?;
    let tools = Verification {
        inventory,
        evaluate,
        foundation: |_, _| Err("unexpected declaration verification".into()),
    };
    let requested_path = "./src//lib.rs";
    let report = verify(
        Request::Function {
            file: requested_path,
            identity: name,
        },
        Ok(root.clone()),
        &tools,
    );
    check_suite_outcome(&report, name, closed)?;
    ensure!(
        report["scope_request"] == json!({"file":requested_path,"function":name,"kind":"function"})
    );
    ensure!(report["selection"] == format!("{name} in {requested_path}"));
    ensure!(report["working_tree"] == command(&root, "git", &["rev-parse", "HEAD^{tree}"])?);
    let journal = Path::new(report["events"].as_str().context("missing event path")?)
        .parent()
        .context("missing journal root")?;
    ensure!(Journal::replay(journal)? == Some(report));
    for directory in [".", "./", "src/lib.rs/", "src/lib.rs/."] {
        let invalid = verify(
            Request::Function {
                file: directory,
                identity: name,
            },
            Ok(root.clone()),
            &tools,
        );
        ensure!(invalid["status"] == "incomplete" && invalid["mutants"] == json!([]));
        ensure!(
            invalid["error"] == format!("expected a workspace-relative source file: {directory}")
        );
    }
    let missing = verify(
        Request::Function {
            file,
            identity: "nowhere",
        },
        Ok(root.clone()),
        &tools,
    );
    ensure!(
        missing["status"] == "incomplete"
            && missing["mutants"] == json!([])
            && missing["error"]
                .as_str()
                .is_some_and(|reason| reason.contains("no production function nowhere"))
    );
    let failed = verify(
        Request::Function {
            file,
            identity: name,
        },
        Err(String::from("missing checkout")),
        &tools,
    );
    ensure!(
        failed["status"] == "incomplete" && failed["error"] == "missing checkout",
        "{failed}"
    );
    let diff = run(None, Ok(root), &tools);
    ensure!(
        diff["status"] == "incomplete"
            && diff["error"]
                .as_str()
                .is_some_and(|reason| reason.contains("empty diff"))
    );
    Ok(())
}

/// Verify selection, source attestation and the final independent verdict through the command.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn campaign(name: &str, threshold: u8, closed: bool) -> Result<()> {
    let tools = Verification {
        inventory,
        evaluate,
        foundation: |_, _| Err("unexpected declaration verification".to_owned()),
    };
    check_root_errors(name, &tools)?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    let src = root.join("src/lib.rs");
    let render = |op: &str| {
        format!(
            "pub fn {name}(x:u8)->bool{{x {op} {threshold}}} pub fn other()->bool{{true}}\n\
        #[cfg(test)] mod tests;\n\
        #[cfg(test)] mod proptests {{mod {name} {{#[test] fn generated(){{}}}}}}\n"
        )
    };
    let status = if closed { "passed" } else { "survived" };
    let suite = root.join("src/tests.rs");
    let boundary = format!("mod {name} {{#[test] fn boundary(){{}}}}");
    fs::write(&suite, &boundary)?;
    fs::write(&src, render("<"))?;
    fs::write(root.join("expected"), format!("{name} {status}"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "original")?;
    fs::write(&src, render(">"))?;
    check_attribution(&root, &tools)?;
    check_malformed(&root, &tools)?;
    fs::write(&suite, boundary.replace("boundary", "boundary_after"))?;
    let report = run(None, Ok(root.join("src").join("..")), &tools);
    check_suite_outcome(&report, name, closed)?;
    let path = Path::new(report["events"].as_str().context("missing event path")?)
        .parent()
        .context("no events directory")?;
    ensure!(
        Journal::replay(path)? == Some(report.clone()),
        "journal differs from output"
    );
    let tree = report["working_tree"].as_str().context("missing tree")?;
    ensure!(command(&root, "git", &["show", &format!("{tree}:src/lib.rs")])? == render(">").trim());
    ensure!(command(&root, "git", &["show", ":src/lib.rs"])? == render("<").trim());
    if closed {
        // A function and an unqualified executable declaration may change in the same file.
        fs::write(
            &src,
            format!("{}\npub const EXTRA: bool = true;\n", render(">")),
        )?;
        let unowned = run(None, Ok(root.clone()), &tools);
        ensure!(
            unowned["status"] == "incomplete"
                && unowned["error"]
                    .as_str()
                    .is_some_and(|message| message.contains("unowned executable")),
            "{unowned}"
        );
        fs::write(&src, render(">"))?;
        check_superseded(&root, &tools)?;
        check_superseded_with_failed_journal(&root, &tools)?;
        check_missing_result(&root, &tools)?;
        check_unrestored(&root, &tools)?;
        check_policy(&root, name, &tools)?;
        // The external suite is now the only modification; its production owner is unchanged.
        fs::write(&suite, boundary.replace("boundary", "different_boundary"))?;
        ensure!(command(&root, "git", &["diff", "--name-only"])? == "src/tests.rs");
        check_malformed(&root, &tools)?;
        let intact = run(None, Ok(root.clone()), &tools);
        check_suite_outcome(&intact, name, true)?;
        fs::write(&suite, boundary.replace("boundary", "boundary_after"))?;
        check_declarations(&root, &tools)?;
    }
    Ok(())
}

/// Check the public account of which suite killed the selected mutation.
fn check_suite_outcome(report: &Value, name: &str, closed: bool) -> Result<()> {
    let status = if closed { "passed" } else { "survived" };
    ensure!(report["status"] == status, "{report}");
    let [owner] = report["scope"]
        .as_array()
        .context("missing selection")?
        .as_slice()
    else {
        anyhow::bail!("wrong scope: {report}")
    };
    ensure!(
        owner
            == &json!({
                "function":name, "name":name, "file":"src/lib.rs", "package":"trial", "target":"trial",
                "unit_prefixes":[format!("tests::{name}::")], "property_prefixes":[format!("proptests::{name}::")]
            }),
        "{report}"
    );
    let [row] = report["mutants"]
        .as_array()
        .context("missing results")?
        .as_slice()
    else {
        anyhow::bail!("wrong results: {report}")
    };
    ensure!(
        row["id"] == "selected"
            && row["function"] == name
            && row["file"] == "src/lib.rs"
            && row["line"].as_u64() == Some(1)
            && row["column"].as_u64().is_some_and(|col| col > 1)
            && row["original"] == ">"
            && row["replacement"] == ">="
            && row["closed"] == closed
            && row["outcome"] == "suites"
    );
    ensure!(
        row["unit"] == "killed" && row["property"] == if closed { "killed" } else { "survived" }
    );
    Ok(())
}

/// Reject a malformed inventory row even when an earlier row selects a valid mutation.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_malformed(root: &Path, tools: &Verification) -> Result<()> {
    let malformed = Verification {
        inventory: |checkout| {
            let mut listed = inventory(checkout)?;
            let mut invalid = listed
                .last()
                .context("missing valid inventory control")?
                .clone();
            invalid.id = MutantId::try_new("invalid-after-valid".to_owned())?;
            invalid.start = usize::MAX - 1;
            invalid.end = usize::MAX;
            listed.push(invalid);
            Ok(listed)
        },
        ..*tools
    };
    let rejected = run(None, Ok(root.to_owned()), &malformed);
    ensure!(
        rejected["status"] == "incomplete"
            && rejected["mutants"] == json!([])
            && rejected["error"].as_str().is_some_and(|error| error
                .contains("mutation invalid-after-valid disagrees with captured bytes")),
        "{rejected}"
    );
    Ok(())
}

/// Root discovery can fail before RTI captures source or creates a journal.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_root_errors(name: &str, tools: &Verification) -> Result<()> {
    for cause in ["superseded: source was saved", "cannot resolve Git root"] {
        let error = run(Some(name), Err(cause.to_owned()), tools);
        ensure!(
            error["selection"] == name
                && error["status"] == "incomplete"
                && error["error"] == cause
                && error["mutants"] == json!([])
                && error["working_tree"].is_null()
        );
    }
    Ok(())
}

/// Record the restore and oracle evidence, exactly as an honest evaluator would.
fn attest(journal: &Journal, observation: &Observation) -> Result<()> {
    journal.record("restored", Some(observation.id.as_inner()), &Value::Null)?;
    journal.record(
        "mutant_verdict",
        Some(observation.id.as_inner()),
        &serde_json::to_value(observation)?,
    )?;
    Ok(())
}

/// A duplicate invalidates both versions of that ID; legitimate unrelated results retain order.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_attribution(root: &Path, tools: &Verification) -> Result<()> {
    let mut verifier = Verification {
        inventory: |checkout| {
            let mut items = inventory(checkout)?;
            let candidate = items.last().context("missing inventory fixture")?.clone();
            for (id, replacement) in [("first", "<="), ("last", "==")] {
                items.push(Candidate {
                    id: MutantId::try_new(id.to_owned())?,
                    replacement: replacement.into(),
                    ..candidate.clone()
                });
            }
            Ok(items)
        },
        evaluate: |checkout, _, output, _, observations| {
            let log = Journal::open(output, checkout.tree().as_inner())?;
            let flipped = fs::read_to_string(checkout.root().join("expected"))?.ends_with("passed");
            let (prior, later) = if flipped {
                (CheckEvidence::Open, CheckEvidence::Structure)
            } else {
                (CheckEvidence::Structure, CheckEvidence::Open)
            };
            for (id, evidence, second) in [
                ("first", CheckEvidence::Proof, false),
                ("selected", prior, false),
                ("selected", later, true),
                ("last", CheckEvidence::Proof, false),
            ] {
                let value = Observation {
                    id: MutantId::try_new(id.to_owned())?,
                    evidence,
                    detail: json!("witness"),
                };
                if !second {
                    attest(&log, &value)?;
                }
                observations.push(value);
            }
            if flipped {
                observations.push(Observation {
                    id: MutantId::try_new("selected".to_owned())?,
                    evidence: CheckEvidence::Proof,
                    detail: json!("third observation"),
                });
            }
            Ok(())
        },
        ..*tools
    };
    let contradictory = run(None, Ok(root.to_owned()), &verifier);
    let survivors = contradictory["mutants"]
        .as_array()
        .context("missing observed mutants")?;
    ensure!(
        contradictory["status"] == "incomplete"
            && survivors
                .iter()
                .map(|row| row["id"].as_str())
                .eq([Some("first"), Some("last")])
            && contradictory["error"]
                .as_str()
                .is_some_and(|error| error.contains("selected") && error.contains("duplicate")),
        "{contradictory}"
    );
    let dir = Path::new(contradictory["events"].as_str().context("missing events")?)
        .parent()
        .context("missing directory")?;
    ensure!(Journal::replay(dir)? == Some(contradictory));
    verifier.evaluate = |checkout, _, output, _, observations| {
        let log = Journal::open(output, checkout.tree().as_inner())?;
        let event = Observation {
            id: MutantId::try_new("first".to_owned())?,
            evidence: CheckEvidence::Proof,
            detail: json!("proof without tests"),
        };
        attest(&log, &event)?;
        observations.push(event);
        anyhow::bail!("ordinary interruption")
    };
    let partial = run(None, Ok(root.to_owned()), &verifier);
    ensure!(
        partial["status"] == "incomplete"
            && partial["mutants"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1)
            && partial["mutants"][0]["id"] == "first"
            && partial["mutants"][0]["closed"] == true
            && partial["mutants"][0]["outcome"] == "proof"
            && partial["error"] == "ordinary interruption",
        "{partial}"
    );
    let partial_dir = Path::new(partial["events"].as_str().context("missing events")?)
        .parent()
        .context("missing directory")?;
    ensure!(Journal::replay(partial_dir)? == Some(partial));
    Ok(())
}

/// A passing declaration check cannot cover an omitted selected mutant.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_missing_result(root: &Path, tools: &Verification) -> Result<()> {
    let document = root.join("README.md");
    fs::write(&document, "A mixed declaration and executable change")?;
    let incomplete = Verification {
        inventory: tools.inventory,
        evaluate: |_, _, _, _, _| Ok(()),
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
    };
    let report = run(None, Ok(root.to_owned()), &incomplete);
    ensure!(
        report["status"] == "incomplete"
            && report["mutants"] == json!([])
            && report["foundation_checks"] == json!(["cargo build"])
            && report["error"]
                .as_str()
                .is_some_and(|message| message.contains("missing mutation results")
                    && message.contains("selected")),
        "{report}"
    );
    let journal = Path::new(
        report["events"]
            .as_str()
            .context("missing incomplete journal")?,
    );
    ensure!(Journal::replay(journal.parent().context("missing run directory")?)? == Some(report));
    let missing_receipt = Verification {
        evaluate: |_, _, _, selected, observations| {
            let [challenge] = selected else {
                anyhow::bail!("expected one mutation")
            };
            observations.push(Observation {
                id: challenge.candidate.id.clone(),
                evidence: CheckEvidence::Structure,
                detail: json!("unrecorded observation"),
            });
            Ok(())
        },
        ..incomplete
    };
    let unconfirmed = run(None, Ok(root.to_owned()), &missing_receipt);
    ensure!(
        unconfirmed["status"] == "incomplete"
            && unconfirmed["mutants"] == json!([])
            && unconfirmed["foundation_checks"] == json!([])
            && unconfirmed["error"] == "missing oracle verdict",
        "{unconfirmed}"
    );
    let events = Path::new(
        unconfirmed["events"]
            .as_str()
            .context("missing run journal")?,
    );
    ensure!(Journal::replay(events.parent().context("missing run directory")?)?.is_none());
    fs::remove_file(document)?;
    Ok(())
}

/// Losing final restoration attestation withdraws active claims while retaining the observations.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_unrestored(root: &Path, tools: &Verification) -> Result<()> {
    let backup = root.join("target/verus-mutants/in-place-original.json");
    let document = root.join("README.md");
    fs::write(&document, "A documentation and executable change")?;
    let interrupted = Verification {
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
        evaluate: |checkout, target, dir, selected, observations| {
            evaluate(checkout, target, dir, selected, observations)?;
            fs::write(
                checkout
                    .root()
                    .join("target/verus-mutants/in-place-original.json"),
                "pending recovery",
            )?;
            Ok(())
        },
        ..*tools
    };
    let report = run(None, Ok(root.to_owned()), &interrupted);
    ensure!(
        report["status"] == "incomplete"
            && report["error"]
                .as_str()
                .is_some_and(|error| error.contains("incomplete restoration"))
            && report["mutants"] == json!([])
            && report["foundation_checks"] == json!([]),
        "{report}"
    );
    let event_file = Path::new(report["events"].as_str().context("missing journal")?);
    let events = fs::read_to_string(event_file)?;
    ensure!(events.contains("mutant_verdict") && events.contains("foundation_passed"));
    ensure!(
        Journal::replay(event_file.parent().context("missing journal directory")?)? == Some(report)
    );
    ensure!(fs::read_to_string(&backup)? == "pending recovery");
    fs::remove_file(backup)?;
    fs::remove_file(document)?;
    Ok(())
}

/// A late source save takes precedence over a child failure and invalidates active verdicts.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_superseded(root: &Path, tools: &Verification) -> Result<()> {
    const SAVE: &str = "// editor saved while RTI was waiting\n";
    let src = root.join("src/lib.rs");
    let original = fs::read(&src)?;
    let misleading = Verification {
        evaluate: |_, _, _, _, _| anyhow::bail!("superseded: source was saved"),
        ..*tools
    };
    let unchanged = run(None, Ok(root.to_owned()), &misleading);
    ensure!(
        unchanged["status"] == "incomplete" && unchanged["error"] == "superseded: source was saved",
        "{unchanged}"
    );
    let document = root.join("README.md");
    fs::write(&document, "Document the selected change")?;
    let mutating = Verification {
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
        evaluate: |checkout, _, _, _, _| {
            fs::write(checkout.root().join("src/lib.rs"), SAVE)?;
            anyhow::bail!("child also failed")
        },
        ..*tools
    };
    let report = run(None, Ok(root.to_owned()), &mutating);
    ensure!(
        report["status"] == "superseded"
            && report["mutants"] == json!([])
            && report["foundation_checks"] == json!([]),
        "{report}"
    );
    ensure!(fs::read_to_string(&src)? == SAVE);
    let path = Path::new(
        report["events"]
            .as_str()
            .context("missing superseded journal")?,
    );
    let receipts = fs::read_to_string(path)?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    let mut saved = receipts
        .iter()
        .filter(|entry| entry["kind"] == "source_superseded");
    let event = saved.next().context("missing supersession event")?;
    ensure!(
        saved.next().is_none() && event["mutant"].is_null() && event["details"] == report["error"]
    );
    ensure!(Journal::replay(path.parent().context("missing journal directory")?)? == Some(report));
    fs::write(src, original)?;
    fs::remove_file(document)?;
    Ok(())
}

/// If journal recording fails after a save, the report still identifies the superseded source.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_superseded_with_failed_journal(root: &Path, tools: &Verification) -> Result<()> {
    let source = root.join("src/lib.rs");
    let original = fs::read(&source)?;
    let interrupted = Verification {
        evaluate: |checkout, _, dir, _, _| {
            fs::write(checkout.root().join("src/lib.rs"), "// newer edit\n")?;
            fs::write(dir.join("events.jsonl"), "invalid journal\n")?;
            anyhow::bail!("child also failed")
        },
        ..*tools
    };
    let report = run(None, Ok(root.to_owned()), &interrupted);
    ensure!(
        report["status"] == "superseded" && report["mutants"] == json!([]),
        "{report}"
    );
    ensure!(fs::read_to_string(&source)? == "// newer edit\n");
    fs::write(source, original)?;
    Ok(())
}

/// Report the outstanding named policy and the genuine test kill when execution ends early.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_interrupted_policy(root: &Path, tools: &Verification) -> Result<()> {
    let interrupted = Verification {
        evaluate: |checkout, target, output, selected, observations| {
            evaluate(checkout, target, output, selected, observations)?;
            anyhow::bail!("interrupted after ordinary tests")
        },
        ..*tools
    };
    let partial = run(None, Ok(root.to_owned()), &interrupted);
    let error = partial["error"]
        .as_str()
        .context("missing partial policy diagnostic")?;
    ensure!(
        partial["status"] == "incomplete"
            && partial["mutants"][0]["closed"] == true
            && partial["mutants"][0]["id"] == "selected"
            && partial["mutants"][0]["outcome"] == "suites"
            && error.contains("selected")
            && error.contains("is contradicted by a test failure")
            && error.contains("interrupted after ordinary tests"),
        "{partial}"
    );
    Ok(())
}

/// Replay the same approved mutation in a mixed diff and a policy-only diff.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_policy(root: &Path, name: &str, tools: &Verification) -> Result<()> {
    let src = "src/lib.rs";
    let start = fs::read_to_string(root.join(src))?
        .find('>')
        .context("missing comparison")?;
    let blob = command(root, "git", &["hash-object", "--no-filters", src])?;
    let policy = root.join(".rti-equivalents.toml");
    let document = format!(
        r#"[[equivalent]]
id = "selected"
file = "src/lib.rs"
source_blob = "{blob}"
start = {start}
original = ">"
replacement = ">="
justification = "scoped policy fixture"
lint = "clippy::bool_comparison"
"#
    );
    fs::write(&policy, document)?;
    // Two generated edits are in scope, but the policy names only one of them.
    let additional_edit = Verification {
        inventory: |checkout| {
            let mut candidates = inventory(checkout)?;
            let mut extra = candidates
                .last()
                .context("missing source mutation")?
                .clone();
            extra.id = MutantId::try_new("source-only".to_owned())?;
            extra.replacement = "<=".into();
            candidates.push(extra);
            Ok(candidates)
        },
        evaluate: |_, _, _, _, _| anyhow::bail!("stop after selection"),
        ..*tools
    };
    let selection = run(None, Ok(root.to_owned()), &additional_edit);
    let journal = selection["events"]
        .as_str()
        .context("missing policy journal")?;
    let receipts = fs::read_to_string(journal)?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    let receipt = receipts
        .iter()
        .find(|entry| entry["kind"] == "policy_mutations_selected")
        .context("missing policy selection event")?;
    ensure!(
        receipt["details"] == json!({"mutants":["selected"],"requires_named_lint":["selected"]}),
        "{receipt}"
    );
    let missed = run(None, Ok(root.to_owned()), tools);
    ensure!(
        missed["status"] == "incomplete"
            && missed["mutants"][0]["id"] == "selected"
            && missed["error"]
                .as_str()
                .is_some_and(|message| message.contains("is contradicted by a test failure")),
        "{missed}"
    );
    check_interrupted_policy(root, tools)?;
    fs::write(root.join("expected"), format!("{name} lint"))?;
    // Keep the fixture's test-double configuration out of the comparison while leaving the source dirty.
    command(root, "git", &["add", "expected"])?;
    commit(root, "choose lint verdict")?;
    let mixed = run(None, Ok(root.to_owned()), tools);
    check_lint_report(&mixed, name)?;
    command(root, "git", &["add", src, "src/tests.rs"])?;
    commit(root, "accept changed source")?;
    let policy_only = run(None, Ok(root.to_owned()), tools);
    check_lint_report(&policy_only, name)?;
    check_policy_campaign(root, tools)?;
    command(root, "git", &["add", ".rti-equivalents.toml"])?;
    commit(root, "review the equivalence")?;
    let committed = run(Some("HEAD"), Ok(root.to_owned()), tools);
    check_lint_report(&committed, name)?;
    let no_change = run(None, Ok(root.to_owned()), tools);
    ensure!(
        no_change["status"] == "incomplete" && no_change["mutants"] == json!([]),
        "{no_change}"
    );
    // Removal must reassess the same mutant under ordinary unit and property evidence.
    fs::remove_file(&policy)?;
    fs::write(root.join("expected"), format!("{name} passed"))?;
    command(root, "git", &["add", "expected"])?;
    commit(root, "choose suite verdicts")?;
    let removal = run(None, Ok(root.to_owned()), tools);
    check_suite_outcome(&removal, name, true)?;
    command(root, "git", &["add", "-u", ".rti-equivalents.toml"])?;
    commit(root, "remove the equivalence")?;
    Ok(())
}

/// A reviewed substitution must belong to the generator for its source function.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_policy_campaign(root: &Path, tools: &Verification) -> Result<()> {
    let wrong_campaign = Verification {
        inventory: |checkout| {
            let mut candidates = inventory(checkout)?;
            let selected = candidates
                .iter_mut()
                .find(|entry| entry.id.as_inner() == "selected")
                .context("missing source mutation")?;
            selected.campaign = MutationCampaign::Exec;
            Ok(candidates)
        },
        ..*tools
    };
    let mismatched = run(None, Ok(root.to_owned()), &wrong_campaign);
    ensure!(
        mismatched["status"] == "incomplete"
            && mismatched["mutants"] == json!([])
            && mismatched["error"]
                .as_str()
                .is_some_and(|error| error.contains("uses campaign exec for a rust function")),
        "{mismatched}"
    );
    Ok(())
}

/// A documentation-only diff reports each completed project check.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_declarations(root: &Path, tools: &Verification) -> Result<()> {
    fs::write(root.join("README.md"), "changed declaration evidence")?;
    let checks = Verification {
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
        ..*tools
    };
    let declaration = run(None, Ok(root.to_owned()), &checks);
    ensure!(
        declaration["status"] == "passed"
            && declaration["mutants"] == json!([])
            && declaration["foundation_checks"] == json!(["cargo build"]),
        "{declaration}"
    );
    Ok(())
}

/// Compare the resolved owner and named lint against this fixture's output.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_lint_report(report: &Value, name: &str) -> Result<()> {
    ensure!(
        report["status"] == "passed"
            && report["scope"]
                .as_array()
                .is_some_and(|owners| owners.len() == 1)
            && report["scope"][0]["function"] == name
            && report["mutants"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1)
            && report["mutants"][0]["outcome"] == "equivalent_by_lint",
        "{report}"
    );
    Ok(())
}

/// Sign fixture commits with isolated author configuration.
fn commit(root: &Path, message: &str) -> Result<()> {
    command(
        root,
        "git",
        &[
            "-c",
            "user.name=RTI",
            "-c",
            "user.email=rti@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            message,
        ],
    )?;
    Ok(())
}

/// Reject an uncommitted type outside the selected commit's declarations.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn nominal_drift() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    let library = root.join("src/lib.rs");
    fs::write(&library, "")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "Create the library")?;
    fs::write(&library, "//! Library description.\n")?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Document the library")?;
    fs::write(
        &library,
        "//! Library description.\npub struct AddedRecord;\n",
    )?;
    let tools = Verification {
        inventory: |_| anyhow::bail!("unexpected mutation discovery"),
        evaluate: |_, _, _, _, _| anyhow::bail!("unexpected mutant check"),
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
    };
    let rejects = |file: &str| -> Result<()> {
        let report = run(Some("HEAD"), Ok(root.clone()), &tools);
        ensure!(
            report["status"] == "incomplete"
                && report["error"]
                    == format!("selected nominal type names differ in the working tree at {file}"),
            "{report}"
        );
        Ok(())
    };
    rejects("src/lib.rs")?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Add the record")?;
    fs::write(&library, "//! Library description.\n")?;
    rejects("src/lib.rs")?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Remove the record")?;
    fs::write(
        &library,
        "//! Library description.\npub struct AddedRecord;\n",
    )?;
    rejects("src/lib.rs")?;
    fs::write(&library, "//! Library description.\n")?;
    let new_file = root.join("src/new.rs");
    fs::write(&new_file, "//! New module.\n")?;
    command(&root, "git", &["add", "src/new.rs"])?;
    commit(&root, "Add a file")?;
    fs::write(&new_file, "//! New module.\npub struct AddedRecord;\n")?;
    rejects("src/new.rs")?;
    fs::remove_file(&new_file)?;
    let report = run(Some("HEAD"), Ok(root.clone()), &tools);
    ensure!(
        report["status"] == "incomplete"
            && report["error"]
                == "selected Rust file is absent from the working tree at src/new.rs",
        "{report}"
    );
    command(&root, "git", &["add", "src/new.rs"])?;
    commit(&root, "Delete the file")?;
    fs::write(&new_file, "//! New module.\n")?;
    let restored = run(Some("HEAD"), Ok(root.clone()), &tools);
    ensure!(
        restored["status"] == "incomplete"
            && restored["error"]
                == "selected Rust file was restored in the working tree at src/new.rs",
        "{restored}"
    );
    Ok(())
}

/// Exercise accepted and rejected presence transitions without invoking Git for every generated input.
pub(super) fn nominal_presence(path_name: &str, record: Option<&str>) -> Result<()> {
    use super::{Change, checked_rust_source};

    let path = Path::new(path_name).with_extension("rs");
    let original = record.map_or_else(String::new, |name| format!("pub struct {name};\n"));
    let edited = format!("//! Revised documentation.\n{original}");
    let declaration = format!("{original}pub struct UnexpectedNominal;\n");
    let change = |after: Option<&str>, working: Option<&str>| Change {
        path: path.clone(),
        before: None,
        after: after.map(|text| text.as_bytes().to_vec()),
        working: working.map(|text| text.as_bytes().to_vec()),
    };
    let matching = change(Some(&original), Some(&edited));
    ensure!(checked_rust_source(&matching)? == Some(original.as_str()));
    ensure!(checked_rust_source(&change(None, None))?.is_none());

    for (candidate, message) in [
        (
            change(Some(&original), None),
            "selected Rust file is absent from the working tree at",
        ),
        (
            change(None, Some(&original)),
            "selected Rust file was restored in the working tree at",
        ),
        (
            change(Some(&original), Some(&declaration)),
            "selected nominal type names differ in the working tree at",
        ),
    ] {
        let result = checked_rust_source(&candidate);
        ensure!(
            matches!(&result, Err(error) if error.to_string() == format!("{message} {}", path.display())),
            "{result:?}"
        );
    }
    Ok(())
}

/// Compare committed and effective declarations, including a type added only in the working tree.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn nominal_changes(name: &str) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    let file = root.join("src/lib.rs");
    let old = format!("pub mod previous {{ pub struct {name}; }}\n");
    fs::write(&file, &old)?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "Original namespace")?;
    let tools = Verification {
        inventory: |_| anyhow::bail!("unexpected mutation discovery"),
        evaluate: |_, _, _, _, _| anyhow::bail!("unexpected mutant check"),
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
    };
    let check = || run(Some("HEAD"), Ok(root.clone()), &tools);
    let drift = |report: Value| -> Result<()> {
        ensure!(
            report["status"] == "incomplete"
                && report["error"]
                    == "selected nominal type names differ in the working tree at src/lib.rs",
            "{report}"
        );
        Ok(())
    };
    let documented = format!("//! Library description.\n{old}");
    fs::write(&file, &documented)?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Document library")?;
    let clean = check();
    ensure!(
        clean["status"] == "passed" && clean["foundation_checks"] == json!(["cargo build"]),
        "{clean}"
    );
    let empty = Verification {
        foundation: |_, _| Ok(Vec::new()),
        ..tools
    };
    let missing = run(Some("HEAD"), Ok(root.clone()), &empty);
    ensure!(
        missing["status"] == "incomplete"
            && missing["error"] == "empty foundation receipt"
            && missing["foundation_checks"] == json!([]),
        "{missing}"
    );
    let added = format!("{documented}pub struct {name} {{ pub word: u64 }}\n");
    fs::write(&file, &added)?;
    drift(check())?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Add homonymous binding")?;
    let check_prior = |receipt: &Value| -> Result<()> {
        ensure!(
            receipt["status"] == "incomplete"
                && receipt["error"].as_str().is_some_and(
                    |error| error.contains(&format!("contains introduced name {name}"))
                ),
            "{receipt}"
        );
        ensure!(receipt["foundation_checks"] == json!([]));
        let events = Path::new(receipt["events"].as_str().context("missing journal")?);
        let contents = fs::read_to_string(events)?;
        let rows: Vec<Value> = contents
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        let requested = rows
            .iter()
            .find(|row| row["kind"] == "nominal_parent_requested")
            .context("missing parent inquiry")?;
        ensure!(requested["details"]["names"] == json!([name]));
        ensure!(
            requested["details"]["left_endpoint"]
                == command(&root, "git", &["rev-parse", "HEAD^"])?
        );
        ensure!(
            Journal::replay(events.parent().context("missing run")?)?.as_ref() == Some(receipt)
        );
        Ok(())
    };
    check_prior(&check())?;
    fs::write(&file, format!("{added}\n// Local commentary.\n"))?;
    check_prior(&check())?;
    let original_body = format!("{added}pub fn counter() -> u8 {{ 1 }}\n");
    fs::write(&file, &original_body)?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Add counter")?;
    let edited_body = original_body.replace("{ 1 }", "{ 2 }");
    fs::write(&file, &edited_body)?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Change counter")?;
    fs::write(&file, format!("{edited_body}pub struct Added{name};\n"))?;
    drift(check())
}

/// Distinguish package verification and source ownership through the foreground entry point.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn declarations(name: &str, verified_first: bool, invalid_byte: u8) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let manifest = |package: &str, verified: bool| {
        format!(
            "[package]\nname='{package}'\nversion='0.1.0'\nedition='2024'\n[package.metadata.verus]\nverify={verified}\n"
        )
    };
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['alpha','beta']\nresolver='3'\n",
    )?;
    let (verified, ordinary) = if verified_first {
        ("alpha", "beta")
    } else {
        ("beta", "alpha")
    };
    for (package, enabled) in [(verified, true), (ordinary, false)] {
        let directory = root.join(package);
        fs::create_dir_all(directory.join("src"))?;
        fs::write(directory.join("Cargo.toml"), manifest(package, enabled))?;
        fs::write(directory.join("src/lib.rs"), "")?;
    }
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initialize two packages")?;
    let tools = Verification {
        inventory: |_| anyhow::bail!("reached inventory"),
        evaluate: |_, _, _, _, _| anyhow::bail!("unexpected mutant execution"),
        foundation: |_, _| Err("reached foundation".to_owned()),
    };
    let check = |expected: &str| -> Result<Value> {
        let report = run(None, Ok(root.clone()), &tools);
        ensure!(
            report["status"] == "incomplete" && report["error"] == expected,
            "{expected}: {report}"
        );
        Ok(report)
    };
    let owner = format!("pub fn {name}() -> bool {{ true }}");
    check_verified_declarations(&root, verified, ordinary, name, &owner, &check)?;
    // Keep the production edit in scope throughout both checks against its manifest.
    let binary = root.join("alpha/src/main.rs");
    fs::write(&binary, format!("fn main() {{}} {owner}"))?;
    let package_manifest = root.join("alpha/Cargo.toml");
    let original = manifest("alpha", verified_first);
    fs::write(
        &package_manifest,
        format!("{original}[[bin]]\nname='alpha'\npath='src/main.rs'\n"),
    )?;
    let bound = check("reached foundation")?;
    ensure!(
        bound["scope"].as_array().is_some_and(|owners| owners
            .iter()
            .any(|item| item["function"] == name && item["file"] == "alpha/src/main.rs")),
        "{bound}"
    );
    fs::write(&package_manifest, original)?;
    let foreign = root.join("alpha/src/Cargo.toml");
    fs::write(&foreign, "[[bin]]\nname='alpha'\npath='main.rs'\n")?;
    check("unsupported changes to Cargo target routing or build configuration")?;
    fs::remove_file(foreign)?;
    fs::remove_file(binary)?;
    let bytes = [invalid_byte];
    let error = str::from_utf8(&bytes)
        .err()
        .context("fixture byte must be invalid UTF-8")?;
    fs::write(root.join("README.md"), bytes)?;
    check(&format!("README.md contains invalid UTF-8: {error}"))?;
    Ok(())
}

/// A ghost declaration can share verification only with its selected local Verus executable.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_verified_declarations(
    root: &Path,
    verified: &str,
    ordinary: &str,
    name: &str,
    owner: &str,
    check: &impl Fn(&str) -> Result<Value>,
) -> Result<()> {
    let declaration =
        "vstd::prelude::verus! { impl Bounds { spec fn first(self) -> usize { self.low } } }";
    for (package, wrapped) in [(verified, true), (ordinary, true), (verified, false)] {
        let file = Path::new(package).join("src/lib.rs");
        let function = if wrapped {
            format!("vstd::prelude::verus! {{ {owner} }}")
        } else {
            owner.to_owned()
        };
        fs::write(root.join(&file), format!("{declaration}\n{function}"))?;
        if wrapped && package == verified {
            let report = check("reached foundation")?;
            let scope = report["scope"]
                .as_array()
                .context("missing verified function scope")?;
            let [selected] = scope.as_slice() else {
                anyhow::bail!("expected one verified function: {report}")
            };
            ensure!(
                selected["function"] == name
                    && selected["package"] == verified
                    && selected["file"] == json!(file),
                "{report}"
            );
        } else {
            check(&format!(
                "unsupported changed declaration or unowned executable in {}: verus! {{ impl Bounds (line 1) }}",
                file.display()
            ))?;
        }
        fs::write(root.join(file), "")?;
    }
    Ok(())
}

/// Qualify newly added multi-hop module routers while rejecting data-only or pre-existing mounts.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn nested_module_routers(name: &str) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let write = |rel: &str, body: &str| -> Result<()> {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(fs::write(path, body)?)
    };
    write(".gitignore", "/target/\n")?;
    write(
        "Cargo.toml",
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    write("src/lib.rs", "//! Root.\n")?;
    write("src/preexisting.rs", "pub fn hidden() -> u8 { 1 }\n")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "Initial")?;
    let tools = Verification {
        inventory: |_| anyhow::bail!("reached discovery"),
        evaluate: |_, _, _, _, _| anyhow::bail!("unexpected mutant check"),
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
    };

    write("src/lib.rs", "//! Root.\npub mod outer;\n")?;
    write(
        "src/outer/mod.rs",
        &format!("//! Outer.\npub mod {name};\n"),
    )?;
    write(
        &format!("src/outer/{name}.rs"),
        "//! Inner.\npub mod leaf;\n",
    )?;
    write(
        &format!("src/outer/{name}/leaf.rs"),
        "//! Leaf.\npub fn check() -> u8 { 1 }\n",
    )?;
    let routed = run(None, Ok(root.clone()), &tools);
    ensure!(
        routed["status"] == "incomplete"
            && routed["error"] == "reached discovery"
            && routed["foundation_checks"] == json!(["cargo build"]),
        "{routed}"
    );
    let scope = routed["scope"].as_array().context("missing routed scope")?;
    let [selected] = scope.as_slice() else {
        anyhow::bail!("expected one routed function: {routed}");
    };
    ensure!(
        selected["function"] == format!("outer::{name}::leaf::check")
            && selected["file"] == format!("src/outer/{name}/leaf.rs"),
        "{routed}"
    );
    let events = Path::new(routed["events"].as_str().context("missing journal")?);
    let rows: Vec<Value> = fs::read_to_string(events)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let scope_event = rows
        .iter()
        .find(|row| row["kind"] == "scope_selected")
        .context("missing scope_selected event")?;
    let mut expected = vec![
        "src/lib.rs".to_owned(),
        "src/outer/mod.rs".to_owned(),
        format!("src/outer/{name}.rs"),
        format!("src/outer/{name}/leaf.rs"),
    ];
    expected.sort();
    ensure!(
        scope_event["details"]["declarations"] == json!(expected),
        "{scope_event}"
    );

    write(
        "src/outer/mod.rs",
        &format!("//! Outer.\npub mod {name};\nconst LIMIT: u8 = 1;\n"),
    )?;
    rejects_declaration("src/outer/mod.rs", &run(None, Ok(root.clone()), &tools))?;

    fs::remove_dir_all(root.join("src/outer"))?;
    write("src/lib.rs", "//! Root.\npub mod empty;\n")?;
    write("src/empty.rs", "//! Data only.\npub struct Empty;\n")?;
    rejects_declaration("src/lib.rs", &run(None, Ok(root.clone()), &tools))?;

    fs::remove_file(root.join("src/empty.rs"))?;
    write("src/lib.rs", "//! Root.\npub mod preexisting;\n")?;
    write(
        "src/preexisting.rs",
        "pub mod leaf;\npub fn hidden() -> u8 { 1 }\n",
    )?;
    write(
        "src/preexisting/leaf.rs",
        "//! Leaf.\npub fn check() -> u8 { 1 }\n",
    )?;
    rejects_declaration("src/lib.rs", &run(None, Ok(root), &tools))
}

/// Assert an incomplete declaration diagnostic names the exact failing source file.
fn rejects_declaration(file: &str, report: &Value) -> Result<()> {
    let prefix = format!("unsupported changed declaration or unowned executable in {file}: ");
    ensure!(
        report["status"] == "incomplete"
            && report["error"]
                .as_str()
                .is_some_and(|message| message.starts_with(&prefix)),
        "{report}"
    );
    Ok(())
}

/// Skip integration tests, fixtures, docs, and non-workspace packages during diff scoping while
/// still rejecting orphan files in `src/` and weakened `clippy.toml` rules.
#[expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "end-to-end fixture verifies mixed, non-production-only, orphan, and clippy diffs"
)]
pub(super) fn skips_non_production_diff_files() -> Result<()> {
    let tools = Verification {
        inventory,
        evaluate,
        foundation: |_, _| Ok(vec!["cargo check".to_owned()]),
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n/xtask/target/\n")?;
    fs::write(
        root.join("clippy.toml"),
        "disallowed-methods = [\"core::primitive::u8::saturating_add\"]\n",
    )?;
    fs::write(
        root.join("src/lib.rs"),
        "pub fn parse(x: u8) -> bool { x < 3 } pub fn other() -> bool { true }\n",
    )?;
    fs::write(root.join("expected"), "parse passed")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    // Mixed diff: production change alongside integration test, fixture, docs, and standalone xtask.
    fs::create_dir_all(root.join("tests/integration"))?;
    fs::create_dir_all(root.join("tests/fixtures"))?;
    fs::create_dir_all(root.join("docs"))?;
    fs::create_dir_all(root.join("xtask/src"))?;
    fs::write(
        root.join("src/lib.rs"),
        "pub fn parse(x: u8) -> bool { x > 3 } pub fn other() -> bool { true }\n",
    )?;
    fs::write(
        root.join("tests/integration/scenario.rs"),
        "#[test] fn end_to_end() {}\n",
    )?;
    fs::write(root.join("tests/fixtures/golden.json"), "{\"ok\":true}\n")?;
    fs::write(root.join("docs/notes.md"), "# Notes\n")?;
    fs::write(
        root.join("xtask/Cargo.toml"),
        "[package]\nname='xtask'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join("xtask/src/main.rs"), "fn main() {}\n")?;

    let mixed = run(None, Ok(root.clone()), &tools);
    check_suite_outcome(&mixed, "parse", true)?;
    let skipped = mixed["skipped"]
        .as_array()
        .context("missing skipped entries")?;
    let skipped_paths: Vec<&str> = skipped
        .iter()
        .filter_map(|entry| entry["path"].as_str())
        .collect();
    for expected_path in [
        "docs/notes.md",
        "tests/fixtures/golden.json",
        "tests/integration/scenario.rs",
        "xtask/Cargo.toml",
        "xtask/src/main.rs",
    ] {
        ensure!(
            skipped_paths.contains(&expected_path),
            "expected {expected_path} in skipped: {mixed}"
        );
    }

    // Commit everything, then edit only non-production files: diff run passes cleanly,
    // and checking an earlier commit ignores nominal drift in skipped non-production files.
    command(&root, "git", &["add", "."])?;
    commit(&root, "mixed commit")?;
    fs::write(
        root.join("tests/integration/scenario.rs"),
        "pub struct DriftedNonProd;\n#[test] fn end_to_end_v2() {}\n",
    )?;
    fs::write(root.join("docs/notes.md"), "# Updated Notes\n")?;
    fs::write(root.join("tests/fixtures/binary.bin"), b"\x89PNG\xff")?;
    let historical_with_non_prod_drift = run(Some("HEAD"), Ok(root.clone()), &tools);
    ensure!(
        historical_with_non_prod_drift["status"] == "passed"
            && historical_with_non_prod_drift["scope"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1 && rows[0]["function"] == "parse"),
        "{historical_with_non_prod_drift}"
    );
    let non_prod_only = run(None, Ok(root.clone()), &tools);
    ensure!(
        non_prod_only["status"] == "passed"
            && non_prod_only["scope"] == json!([])
            && non_prod_only["skipped"]
                .as_array()
                .is_some_and(|rows| rows.len() == 3),
        "{non_prod_only}"
    );

    // An orphan Rust file inside src/ must still fail closed.
    fs::write(root.join("src/orphan.rs"), "pub fn unused() {}\n")?;
    let orphan = run(None, Ok(root.clone()), &tools);
    ensure!(
        orphan["status"] == "incomplete"
            && orphan["error"].as_str().is_some_and(
                |msg| msg.contains("no library or binary declares source src/orphan.rs")
            ),
        "{orphan}"
    );
    fs::remove_file(root.join("src/orphan.rs"))?;

    // Weakening clippy.toml must still fail closed.
    fs::write(root.join("clippy.toml"), "disallowed-methods = []\n")?;
    let weakened_clippy = run(None, Ok(root), &tools);
    ensure!(
        weakened_clippy["status"] == "incomplete"
            && weakened_clippy["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("no qualification")),
        "{weakened_clippy}"
    );
    Ok(())
}

/// Record explicit zero-mutant evidence and pass cleanly when a selected trivial function has no mutants.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn zero_mutant_function() -> Result<()> {
    use super::{Request, verify};

    let tools = Verification {
        inventory: |_| Ok(Vec::new()),
        foundation: |_, _| Err("unexpected declaration verification".into()),
        evaluate: |_, _, _, _, _| Err(anyhow::anyhow!("unexpected empty evaluation")),
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn noop() {}\n")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    let report = verify(
        Request::Function {
            file: "src/lib.rs",
            identity: "noop",
        },
        Ok(root),
        &tools,
    );
    ensure!(
        report["status"] == "passed"
            && report["mutants"] == json!([])
            && report["zero_mutant_functions"]
                == json!([{
                    "function": "noop",
                    "file": "src/lib.rs",
                    "reason": "no viable mutation sites",
                }]),
        "{report}"
    );
    let journal = Path::new(report["events"].as_str().context("missing event path")?)
        .parent()
        .context("missing journal root")?;
    ensure!(Journal::replay(journal)? == Some(report));
    Ok(())
}
