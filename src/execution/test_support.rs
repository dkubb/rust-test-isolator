//! Shared test configuration and mutation-runner controls.
#![expect(
    clippy::expect_used,
    reason = "a failed fixture prerequisite or unexpected outcome must fail its test"
)]
#![expect(
    clippy::too_many_lines,
    reason = "keep the complete baseline and mutation trace in the fixture"
)]
use super::{
    Campaign, Challenge, CheckEvidence, Edit, ExecutionError, Journal, Observation, auto_candidate,
    oracle, oracle_with, receipt, run,
};
use crate::checkout::GitTreeId;
pub(super) use crate::discovery::test_support::cases;
use crate::discovery::test_support::{Stub, challenge, output};
use crate::mutation::{MutantId, MutationCampaign};
use crate::test_support::write_test_executable;
use crate::workspace::SourcePath;
use core::num::NonZeroUsize;
use core::slice;
use serde_json::json;
use std::ffi::OsStr;
use std::{
    fs, io,
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Output},
};
/// Demand the exact selected set, native outcome and independent oracle receipt.
#[expect(
    clippy::indexing_slicing,
    reason = "the fixture creates the report objects before editing them"
)]
pub(super) fn results(name: &str) {
    let dir = tempfile::tempdir().expect("fixture");
    let outside = tempfile::tempdir().expect("externally shared target");
    let mut item = challenge(name);
    item.candidate.id = MutantId::try_new(format!("--{name}")).expect("valid fixture mutant ID");
    mixed_results(dir.path(), name);
    for mode in [
        "open",
        "proof",
        "unlocated",
        "native-open",
        "native-proof",
        "proof-exit-error",
        "survivor-exit-success",
        "missing",
        "changed",
        "duplicate",
        "timeout",
        "unreported",
    ] {
        let folder = dir.path().join(mode);
        fs::create_dir_all(&folder).expect("evidence directory");
        Journal::create(
            &folder,
            &GitTreeId::try_new("0".repeat(40)).expect("fixture tree ID"),
        )
        .expect("journal");
        let physical = dir.path().canonicalize().expect("physical checkout");
        let configured = if mode == "proof" {
            outside.path().to_owned()
        } else {
            dir.path().join("target")
        };
        let expected = if mode == "proof" {
            outside
                .path()
                .canonicalize()
                .expect("external target")
                .join("rti-checkouts")
                .join(physical.strip_prefix("/").expect("Unix root"))
        } else {
            physical.join("target")
        };
        let stub = Stub(dir.path(), |command: &mut Command, edits: &[Edit]| {
            assert_eq!(edits.len(), 1);
            let edit = edits.first().expect("declared edit");
            assert_eq!(
                (
                    &edit.id,
                    &edit.path,
                    *edit.substitution.span().start(),
                    *edit.substitution.span().end()
                ),
                (&item.candidate.id, &item.candidate.file, 1, 2)
            );
            assert_eq!(edit.substitution.original().as_bytes(), b">");
            assert_eq!(edit.substitution.replacement().as_bytes(), b">=");
            let ctx: Campaign =
                serde_json::from_slice(&fs::read(folder.join("campaign.json")).expect("context"))
                    .expect("parse context");
            assert_eq!(ctx.tree.as_inner(), &"0".repeat(40));
            let args = command.get_args().collect::<Vec<_>>();
            assert!(args.windows(2).any(|pair| pair == ["--jobs", "1"]));
            assert!(args.contains(&"--in-place".as_ref()));
            let selected_id = format!("--mutant={}", item.candidate.id);
            assert!(args.contains(&selected_id.as_ref()));

            for key in ["CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"] {
                assert!(
                    command
                        .get_envs()
                        .any(|(actual, value)| actual == key && value == Some(expected.as_os_str()))
                );
            }
            let expected_threads = (mode == "proof").then_some(OsStr::new("2"));
            assert_eq!(
                command
                    .get_envs()
                    .find_map(|(actual, value)| (actual == "RTI_VERUS_THREADS").then_some(value))
                    .flatten(),
                expected_threads
            );
            let fork_verdict = match mode {
                "proof" | "unlocated" | "native-proof" | "proof-exit-error" => "killed-by-proof",
                "timeout" => "timeout",
                _ => "survived",
            };
            let mut row = json!({"mutant":item.candidate,"outcome":fork_verdict,"kill":{"kind":"postcondition","line":u8::BITS}});
            match mode {
                "unlocated" => row["kill"]["line"] = json!(u8::MIN),
                "changed" => row["mutant"]["replacement"] = json!("invalid"),
                _ => {}
            }
            if mode != "unreported" {
                let evidence = if matches!(
                    mode,
                    "proof" | "unlocated" | "native-open" | "proof-exit-error"
                ) {
                    CheckEvidence::Proof
                } else {
                    CheckEvidence::Open
                };
                receipt(&ctx, &item, evidence, json!({"source":"fixture"}))
                    .expect("record observation");
            }
            let rows = match mode {
                "missing" => Vec::new(),
                "duplicate" => vec![row.clone(), row],
                _ => vec![row],
            };
            let status = i32::from(!matches!(
                mode,
                "proof" | "unlocated" | "native-proof" | "survivor-exit-success"
            ));
            Ok(output(
                status,
                &json!({"schema_version":super::REPORT_VERSION,"results":rows}),
            ))
        });
        let mut items = Vec::new();
        let jobs = (mode == "proof").then(|| NonZeroUsize::new(2).expect("nonzero jobs"));
        let actual = run(
            &stub,
            &configured,
            &folder,
            slice::from_ref(&item),
            jobs,
            &mut items,
        );
        if matches!(mode, "open" | "proof") {
            actual.expect("complete expected result");
            assert_eq!(items.len(), 1);
            assert_eq!(items.first().expect("entry").id, item.candidate.id);
        } else {
            let err = actual.expect_err("rejected mode must fail");
            assert_results_rejection(mode, &item.candidate.id, &err);
            assert!(items.is_empty(), "{mode}");
        }
    }
}

/// Assert the inner corroboration failure for an `IncompleteMutants` rejection mode.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "match borrows failures slice without ref patterns"
)]
fn assert_incomplete_cause(mode: &str, expected_id: &MutantId, err: &ExecutionError) -> bool {
    let ExecutionError::IncompleteMutants { failures } = err else {
        return false;
    };
    let [failure] = failures.as_slice() else {
        return false;
    };
    if &failure.id != expected_id {
        return false;
    }
    match mode {
        "timeout" => matches!(
            &*failure.cause,
            ExecutionError::MutantIncomplete { id, outcome, log }
                if id == expected_id && outcome == "timeout" && log.is_null()
        ),
        "unreported" => matches!(
            &*failure.cause,
            ExecutionError::MissingOracleReceipt { id, source }
                if id == expected_id && source.kind() == io::ErrorKind::NotFound
        ),
        "unlocated" | "native-open" => matches!(
            &*failure.cause,
            ExecutionError::UnlocatedProofRejection { id } if id == expected_id
        ),
        "native-proof" => matches!(
            &*failure.cause,
            ExecutionError::ForkAndOracleDisagree { id } if id == expected_id
        ),
        _ => false,
    }
}

/// Assert the exact typed error returned for each rejected `results` fixture mode.
fn assert_results_rejection(mode: &str, expected_id: &MutantId, err: &ExecutionError) {
    let matched = match mode {
        "missing" => matches!(
            err,
            ExecutionError::MissingMutantResults { ids } if ids.as_slice() == [expected_id.clone()]
        ),
        "duplicate" => matches!(err, ExecutionError::UnexpectedOrDuplicateResult),
        "changed" => matches!(
            err,
            ExecutionError::MutantDefinitionChanged { id } if id == expected_id
        ),
        "proof-exit-error" | "survivor-exit-success" => {
            matches!(err, ExecutionError::RunnerExitDisagrees)
        }
        _ => assert_incomplete_cause(mode, expected_id, err),
    };
    assert!(matched, "unexpected error for mode {mode}: {err:?}");
}

/// Exercise pre-runner rejection boundaries (`EmptySelection`, `StaleReceipt`).
fn early_rejection_cases(root: &Path, configured: &Path, item: &Challenge) {
    use core::sync::atomic::{AtomicBool, Ordering};

    let invoked = AtomicBool::new(false);
    let no_call = Stub(root, |_: &mut Command, _: &[Edit]| {
        invoked.store(true, Ordering::SeqCst);
        Ok(output(0, &json!({})))
    });
    let mut observations = Vec::new();
    let empty_err = run(
        &no_call,
        configured,
        &root.join("empty"),
        &[],
        None,
        &mut observations,
    )
    .expect_err("empty selection must fail");
    assert!(matches!(empty_err, ExecutionError::EmptySelection));
    assert!(!invoked.load(Ordering::SeqCst) && observations.is_empty());

    let stale_dir = root.join("stale");
    fs::create_dir_all(&stale_dir).expect("stale dir");
    Journal::create(
        &stale_dir,
        &GitTreeId::try_new("0".repeat(40)).expect("fixture tree ID"),
    )
    .expect("stale journal");
    let stale_receipt = stale_dir.join(format!("{}.json", item.candidate.id));
    fs::write(&stale_receipt, "preserved-receipt").expect("seed stale receipt");
    let stale_err = run(
        &no_call,
        configured,
        &stale_dir,
        slice::from_ref(item),
        None,
        &mut observations,
    )
    .expect_err("stale receipt must fail");
    assert!(
        matches!(&stale_err, ExecutionError::StaleReceipt { id } if *id == item.candidate.id),
        "unexpected stale error: {stale_err:?}"
    );
    assert!(!invoked.load(Ordering::SeqCst) && observations.is_empty());
    assert_eq!(
        fs::read_to_string(&stale_receipt).expect("stale receipt preserved"),
        "preserved-receipt"
    );
}

/// Exercise report-level rejection boundaries (`RunnerReportParse`, `InvalidRunnerReport`, `DuplicateChallenge`).
fn report_rejection_cases(root: &Path, configured: &Path, item: &Challenge) {
    use core::error::Error as _;
    const UNSUPPORTED_SCHEMA_VERSION: u64 = 99;

    let mut observations = Vec::new();
    let parse_stub = Stub(root, |_: &mut Command, _: &[Edit]| {
        Ok(Output {
            status: ExitStatus::from_raw(256),
            stdout: b"{not-json".to_vec(),
            stderr: b"runner crashed".to_vec(),
        })
    });
    let bad_json = root.join("bad-json");
    fs::create_dir_all(&bad_json).expect("bad-json dir");
    Journal::create(
        &bad_json,
        &GitTreeId::try_new("0".repeat(40)).expect("fixture tree ID"),
    )
    .expect("bad-json journal");
    let parse_err = run(
        &parse_stub,
        configured,
        &bad_json,
        slice::from_ref(item),
        None,
        &mut observations,
    )
    .expect_err("malformed stdout must fail");
    assert!(matches!(
        &parse_err,
        ExecutionError::RunnerReportParse { diagnostic, source }
            if diagnostic.contains("runner crashed") && !source.to_string().is_empty()
    ));
    assert!(parse_err.source().is_some() && observations.is_empty());

    let schema_stub = Stub(root, |_: &mut Command, _: &[Edit]| {
        Ok(output(
            0,
            &json!({"schema_version": UNSUPPORTED_SCHEMA_VERSION, "results": []}),
        ))
    });
    let bad_schema = root.join("bad-schema");
    fs::create_dir_all(&bad_schema).expect("bad-schema dir");
    Journal::create(
        &bad_schema,
        &GitTreeId::try_new("0".repeat(40)).expect("fixture tree ID"),
    )
    .expect("bad-schema journal");
    let schema_err = run(
        &schema_stub,
        configured,
        &bad_schema,
        slice::from_ref(item),
        None,
        &mut observations,
    )
    .expect_err("unsupported schema version must fail");
    assert!(matches!(
        schema_err,
        ExecutionError::InvalidRunnerReport { diagnostic } if !diagnostic.is_empty()
    ));
    assert!(observations.is_empty());

    let dup_stub = Stub(root, |_: &mut Command, _: &[Edit]| {
        Ok(output(
            1,
            &json!({"schema_version": super::REPORT_VERSION, "results": []}),
        ))
    });
    let dup_dir = root.join("dup-challenge");
    fs::create_dir_all(&dup_dir).expect("dup-challenge dir");
    Journal::create(
        &dup_dir,
        &GitTreeId::try_new("0".repeat(40)).expect("fixture tree ID"),
    )
    .expect("dup-challenge journal");
    let dup_err = run(
        &dup_stub,
        configured,
        &dup_dir,
        &[item.clone(), item.clone()],
        None,
        &mut observations,
    )
    .expect_err("duplicate selected challenge must fail");
    assert!(matches!(dup_err, ExecutionError::DuplicateChallenge));
    assert!(observations.is_empty());
}

/// Exercise per-mutant corroboration errors (`MissingRunnerOutcome`, `MisattributedOracleReceipt`).
fn corroboration_rejection_cases(root: &Path, configured: &Path, item: &Challenge) {
    let mut observations = Vec::new();
    let missing_outcome_stub = Stub(root, |_: &mut Command, _: &[Edit]| {
        Ok(output(
            1,
            &json!({"schema_version": super::REPORT_VERSION, "results": [{"mutant": item.candidate}]}),
        ))
    });
    let missing_dir = root.join("missing-outcome");
    fs::create_dir_all(&missing_dir).expect("missing-outcome dir");
    Journal::create(
        &missing_dir,
        &GitTreeId::try_new("0".repeat(40)).expect("fixture tree ID"),
    )
    .expect("missing-outcome journal");
    let missing_outcome_err = run(
        &missing_outcome_stub,
        configured,
        &missing_dir,
        slice::from_ref(item),
        None,
        &mut observations,
    )
    .expect_err("missing outcome must fail");
    assert!(matches!(
        missing_outcome_err,
        ExecutionError::IncompleteMutants { failures }
            if matches!(
                failures.as_slice(),
                [failure] if failure.id == item.candidate.id
                    && matches!(&*failure.cause, ExecutionError::MissingRunnerOutcome)
            )
    ));
    assert!(observations.is_empty());

    let misattr_dir = root.join("misattributed");
    fs::create_dir_all(&misattr_dir).expect("misattributed dir");
    Journal::create(
        &misattr_dir,
        &GitTreeId::try_new("0".repeat(40)).expect("fixture tree ID"),
    )
    .expect("misattributed journal");
    let other_id = MutantId::try_new(String::from("other-id")).expect("valid other ID");
    let misattr_stub = Stub(root, |_: &mut Command, _: &[Edit]| {
        let fake_obs = super::Observation {
            id: other_id.clone(),
            evidence: CheckEvidence::Open,
            detail: json!("wrong owner"),
        };
        fs::write(
            misattr_dir.join(format!("{}.json", item.candidate.id)),
            serde_json::to_vec(&fake_obs).expect("encode receipt"),
        )
        .expect("write misattributed receipt");
        Ok(output(
            1,
            &json!({"schema_version": super::REPORT_VERSION, "results": [{"mutant": item.candidate, "outcome": "survived"}]}),
        ))
    });
    let misattr_err = run(
        &misattr_stub,
        configured,
        &misattr_dir,
        slice::from_ref(item),
        None,
        &mut observations,
    )
    .expect_err("misattributed receipt must fail");
    assert!(matches!(
        misattr_err,
        ExecutionError::IncompleteMutants { failures }
            if matches!(
                failures.as_slice(),
                [failure] if failure.id == item.candidate.id
                    && matches!(&*failure.cause, ExecutionError::MisattributedOracleReceipt)
            )
    ));
    assert!(observations.is_empty());
}

/// Exercise direct error boundaries for empty, stale, malformed, duplicate, and misattributed runs.
pub(super) fn error_boundary_cases() {
    let dir = tempfile::tempdir().expect("boundary fixture");
    let root = dir.path();
    let configured = root.join("target");
    let item = challenge("bound");
    early_rejection_cases(root, &configured, &item);
    report_rejection_cases(root, &configured, &item);
    corroboration_rejection_cases(root, &configured, &item);
}

/// Keep each confirmed success around an infrastructure failure and reject a corrupted inventory.
fn mixed_results(root: &Path, name: &str) {
    let selected = [
        challenge(&format!("{name}-a")),
        challenge(&format!("{name}-b")),
        challenge(&format!("{name}-c")),
    ];
    for duplicate in [false, true] {
        let folder = root.join(if duplicate { "tampered" } else { "partial" });
        fs::create_dir_all(&folder).expect("campaign directory");
        Journal::create(
            &folder,
            &GitTreeId::try_new("0".repeat(40)).expect("fixture tree ID"),
        )
        .expect("original");
        let stub = Stub(root, |_: &mut Command, _: &[Edit]| {
            let ctx: Campaign = serde_json::from_slice(
                &fs::read(folder.join("campaign.json")).expect("read context"),
            )
            .expect("campaign");
            let [before, failed, after] = selected.each_ref();
            for candidate in [before, after] {
                receipt(
                    &ctx,
                    candidate,
                    CheckEvidence::Open,
                    json!({"source":"fixture"}),
                )
                .expect("valid evidence");
            }
            let ok = |item: &Challenge| json!({"mutant":item.candidate,"outcome":"survived"});
            Ok(output(
                1,
                &json!({"schema_version": super::REPORT_VERSION, "results":[
                    ok(before), {"mutant":failed.candidate,"outcome":"infrastructure-failure","log":"worker.log"}, ok(if duplicate { before } else { after })
                ]}),
            ))
        });
        let mut retained = Vec::new();
        let error = run(
            &stub,
            &root.join("target"),
            &folder,
            &selected,
            None,
            &mut retained,
        )
        .expect_err("run incomplete");
        let [before, failed, after] = selected.each_ref();
        if duplicate {
            assert!(
                retained.is_empty() && matches!(error, ExecutionError::UnexpectedOrDuplicateResult)
            );
        } else {
            assert!(matches!(
                error,
                ExecutionError::IncompleteMutants { failures }
                    if matches!(
                        failures.as_slice(),
                        [failure] if failure.id == failed.candidate.id
                            && matches!(
                                &*failure.cause,
                                ExecutionError::MutantIncomplete { id, outcome, log }
                                    if *id == failed.candidate.id
                                        && outcome == "infrastructure-failure"
                                        && log == "worker.log"
                            )
                    )
            ));
            assert_eq!(
                retained.iter().map(|row| &row.id).collect::<Vec<_>>(),
                [&before.candidate.id, &after.candidate.id]
            );
        }
    }
}

/// Assert an active-edit lookup fails with the expected mismatch or ambiguity variant.
fn assert_active_edit_rejection(reason: &str, chosen: Result<Option<&Challenge>, ExecutionError>) {
    if reason == "duplicate" {
        assert!(matches!(
            chosen.expect_err("duplicate identity must fail"),
            ExecutionError::AmbiguousActiveEdit
        ));
    } else {
        assert!(matches!(
            chosen.expect_err("identity must be unique"),
            ExecutionError::ActiveEditMismatch
        ));
    }
}

/// Assert invalid oracle arguments return their exact typed `ExecutionError` variants.
fn assert_invalid_oracle_calls(folder: &Path) {
    use super::OracleRequest;

    let other_pkg = OracleRequest::parse("baseline", "other").expect("valid baseline request");
    assert!(matches!(
        oracle(folder, &other_pkg).expect_err("unknown package must fail"),
        ExecutionError::UnknownPackage { package } if package == "other"
    ));
    let missing_mutant = OracleRequest::parse("mutant", "missing").expect("valid mutant request");
    assert!(matches!(
        oracle(folder, &missing_mutant).expect_err("missing mutant must fail"),
        ExecutionError::UnexpectedMutationId
    ));
    assert!(matches!(
        OracleRequest::parse("unknown", "demo").expect_err("unknown phase must fail"),
        ExecutionError::UnknownOraclePhase { phase } if phase == "unknown"
    ));
}

/// Exercise callback identity against both the prepared edit and the bytes on disk.
#[expect(
    clippy::indexing_slicing,
    reason = "the fixture creates the observation objects before editing them"
)]
pub(super) fn callback(name: &str) {
    let dir = tempfile::tempdir().expect("fixture");
    let root = dir.path();
    let folder = root.join("target/evidence");
    fs::create_dir_all(&folder).expect("evidence");
    let tree = GitTreeId::try_new("0".repeat(40)).expect("canonical fixture tree ID");
    Journal::create(&folder, &tree).expect("journal");
    fs::create_dir_all(root.join("src")).expect("source directory");
    fs::create_dir_all(root.join("target/verus-mutants")).expect("recovery directory");
    let item = challenge(name);
    let backup = root.join("target/verus-mutants/in-place-original.json");
    let mut campaign = Campaign {
        root: root.into(),
        tree,
        output: folder.clone(),
        selected: vec![item.clone()],
    };
    assert!(
        auto_candidate(&campaign, "demo")
            .expect("no pending edit")
            .is_none()
    );
    fs::write(root.join(&item.candidate.file), "a>=b").expect("applied edit");
    fs::write(
        &backup,
        serde_json::to_vec(&json!({"original":"a>b","file":item.candidate.file})).expect("JSON"),
    )
    .expect("backup");
    for reason in [
        "package",
        "campaign",
        "file",
        "fragment",
        "patch",
        "duplicate",
        "valid",
    ] {
        let mut other = item.clone();
        match reason {
            "package" => {
                use crate::workspace::PackageName;
                other.candidate.package =
                    PackageName::try_new("another".to_owned()).expect("fixture package");
            }
            "campaign" => other.candidate.campaign = MutationCampaign::Exec,
            "file" => {
                other.candidate.file =
                    SourcePath::try_new("src/main.rs".to_owned()).expect("fixture path");
            }
            "fragment" => {
                use crate::SourceSubstitution;
                use std::sync::Arc;
                other.candidate.substitution = Arc::new(
                    SourceSubstitution::try_new(
                        *other.candidate.substitution.span(),
                        "!".into(),
                        other.candidate.substitution.replacement().clone(),
                    )
                    .expect("fixture substitution"),
                );
            }
            "patch" => {
                use crate::SourceSubstitution;
                use std::sync::Arc;
                other.candidate.substitution = Arc::new(
                    SourceSubstitution::try_new(
                        *other.candidate.substitution.span(),
                        other.candidate.substitution.original().clone(),
                        "<".into(),
                    )
                    .expect("fixture substitution"),
                );
            }
            _ => {}
        }
        campaign.selected = vec![other];
        if reason == "duplicate" {
            campaign.selected.push(item.clone());
        }
        let chosen = auto_candidate(&campaign, "demo");
        if reason == "valid" {
            assert_eq!(
                chosen.expect("unique edit").expect("active").candidate.id,
                item.candidate.id
            );
        } else {
            assert_active_edit_rejection(reason, chosen);
        }
    }
    for unrelated in ["src/missing.rs", "src"] {
        fs::write(
            &backup,
            serde_json::to_vec(&json!({"original":"a>b","file":unrelated})).expect("JSON"),
        )
        .expect("replace recovery record");
        assert!(matches!(
            auto_candidate(&campaign, "demo")
                .expect_err("source is outside the campaign selection"),
            ExecutionError::ActiveEditMismatch
        ));
    }
    fs::write(
        &backup,
        serde_json::to_vec(&json!({"original":"a>b","file":item.candidate.file})).expect("JSON"),
    )
    .expect("restore valid recovery record");
    let fake = |tool: &str, body: &str| -> PathBuf {
        let path = folder.join(tool);
        write_test_executable(
            &path,
            &format!(
                "#!/bin/sh\necho {tool} >> '{}'\n{body}\n",
                folder.join("invoked").display()
            ),
        )
        .expect("fixture executable");
        path
    };
    let cargo = fake("cargo", "exit 17");
    let verifier = fake(
        "verifier",
        "echo 'verification results:: 0 verified, 1 errors'; echo 'error: postcondition not satisfied' >&2; echo 'error: could not compile `demo` (lib) due to 1 previous error' >&2; exit 101",
    );
    let mut proof = item.clone();
    proof.candidate.id = MutantId::try_new("VM-proof".to_owned()).expect("valid fixture mutant ID");
    proof.candidate.campaign = MutationCampaign::Exec;
    proof.verus_verified = true;
    let mut unverified_exec = item.clone();
    unverified_exec.candidate.id =
        MutantId::try_new("VM-plain-verin".to_owned()).expect("valid fixture mutant ID");
    unverified_exec.candidate.campaign = MutationCampaign::Exec;
    unverified_exec.verus_verified = false;
    campaign.selected = vec![proof, unverified_exec, item];
    fs::write(
        folder.join("campaign.json"),
        serde_json::to_vec(&campaign).expect("JSON"),
    )
    .expect("campaign");
    assert_invalid_oracle_calls(&folder);
    for (phase, key, tool) in [
        ("mutant", "VM-proof", "verifier"),
        ("mutant", "VM-plain-verin", "cargo"),
        ("baseline", "demo", "verifier"),
        ("auto", "demo", "cargo"),
    ] {
        fs::write(folder.join("invoked"), "").expect("reset tool log");
        let request = super::OracleRequest::parse(phase, key).expect("valid oracle request");
        oracle_with(&folder, &request, &cargo, &verifier, None, &mut Vec::new())
            .expect_err("controlled subprocess failure");
        assert_eq!(
            fs::read_to_string(folder.join("invoked"))
                .expect("invocation log")
                .trim_end(),
            tool
        );
    }
    let events = fs::read_to_string(folder.join("events.jsonl")).expect("observed journal");
    let parsed_events: Vec<serde_json::Value> = events
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("journal event"))
        .collect();
    let verification: Vec<serde_json::Value> = parsed_events
        .iter()
        .filter(|event| {
            matches!(
                event["kind"].as_str(),
                Some("verification_started" | "verification_finished")
            )
        })
        .cloned()
        .collect();
    let [mutant_start, mutant_end, original_start, original_end]: [serde_json::Value; 4] =
        verification
            .try_into()
            .expect("expected two lifecycle events per verifier invocation");
    assert_eq!(
        parsed_events
            .iter()
            .filter(|event| event["kind"] == "verification_attempt")
            .count(),
        2
    );
    for (start, end, id) in [
        (mutant_start, mutant_end, Some("VM-proof")),
        (original_start, original_end, None),
    ] {
        assert_eq!(start["kind"], "verification_started");
        assert_eq!(end["kind"], "verification_finished");
        assert_eq!(start["mutant"].as_str(), id);
        assert_eq!(end["mutant"].as_str(), id);
        assert_eq!(start["details"], end["details"]["scope"]);
        assert_eq!(end["details"]["scope"]["package"], "demo");
        assert!(
            end["details"]["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("Verus verification failed for "))
        );
    }
    let result: Observation =
        serde_json::from_slice(&fs::read(folder.join("VM-proof.json")).expect("proof receipt"))
            .expect("parse proof");
    assert_eq!(result.evidence, CheckEvidence::Proof);
    // Reading `campaign.json` from a separate context directory still appends to `campaign.output`.
    let separate_context = root.join("separate-oracle-ctx");
    fs::create_dir_all(&separate_context).expect("separate context dir");
    fs::write(
        separate_context.join("campaign.json"),
        serde_json::to_vec(&campaign).expect("campaign json"),
    )
    .expect("write separate campaign");
    let before_count = fs::read_to_string(folder.join("events.jsonl"))
        .expect("events before")
        .lines()
        .count();
    let separate_req = super::OracleRequest::parse("auto", "demo").expect("valid auto request");
    oracle_with(
        &separate_context,
        &separate_req,
        &cargo,
        &verifier,
        None,
        &mut Vec::new(),
    )
    .expect_err("controlled cargo failure");
    assert!(
        !separate_context.join("events.jsonl").exists(),
        "context directory must not create a separate journal"
    );
    let after_count = fs::read_to_string(folder.join("events.jsonl"))
        .expect("events after")
        .lines()
        .count();
    assert!(
        after_count > before_count,
        "oracle must append events to campaign.output"
    );
    worker_oracle_phases(root, &folder, &cargo, &verifier, &campaign);
    structure_oracle(root, &folder, &cargo, &campaign);
}

/// Exercise `worker-baseline`, `worker-auto`, and `worker-mutant` verification and fail-closed errors.
fn worker_oracle_phases(
    root: &Path,
    folder: &Path,
    cargo: &Path,
    verifier: &Path,
    existing: &Campaign,
) {
    let rust_item = existing.selected.last().expect("rust challenge").clone();
    let rust_id = rust_item.candidate.id.clone();
    let rust_campaign = Campaign {
        root: existing.root.clone(),
        tree: existing.tree.clone(),
        output: existing.output.clone(),
        selected: vec![rust_item],
    };
    let worker_ctx = folder.join("worker-ctx");
    fs::create_dir_all(&worker_ctx).expect("worker ctx");
    fs::write(
        worker_ctx.join("campaign.json"),
        serde_json::to_vec(&rust_campaign).expect("worker campaign"),
    )
    .expect("write worker campaign");
    let worker_baseline =
        super::OracleRequest::parse("worker-baseline", "demo").expect("worker-baseline");
    let worker_auto = super::OracleRequest::parse("worker-auto", "demo").expect("worker-auto");
    let worker_mutant =
        super::OracleRequest::parse("worker-mutant", rust_id.as_inner()).expect("worker-mutant");
    // Missing persisted scope fails closed with typed MissingBaselineScope.
    let missing = oracle_with(
        &worker_ctx,
        &worker_baseline,
        cargo,
        verifier,
        None,
        &mut Vec::new(),
    )
    .expect_err("missing scope must fail closed");
    assert_eq!(
        missing.to_string(),
        format!("missing baseline scope for {rust_id}")
    );
    assert!(matches!(
        missing,
        ExecutionError::MissingBaselineScope { id } if id == rust_id
    ));
    assert_eq!(
        ExecutionError::WorkerBaselineInventoryMismatch {
            id: rust_id.clone()
        }
        .to_string(),
        format!("worker clone baseline test inventory diverged for {rust_id}")
    );
    // Worker-baseline with a Verus-verified shard runs Verus inside the worker clone too.
    let verus_ctx = folder.join("worker-verus-ctx");
    fs::create_dir_all(&verus_ctx).expect("verus worker ctx");
    fs::write(
        verus_ctx.join("campaign.json"),
        serde_json::to_vec(existing).expect("verus worker campaign"),
    )
    .expect("write verus worker campaign");
    fs::write(folder.join("invoked"), "").expect("reset log");
    oracle_with(
        &verus_ctx,
        &worker_baseline,
        cargo,
        verifier,
        None,
        &mut Vec::new(),
    )
    .expect_err("verus worker-baseline must execute verifier in clone");
    assert_eq!(
        fs::read_to_string(folder.join("invoked"))
            .expect("invoked log")
            .trim_end(),
        "verifier"
    );
    // Worker-auto with no active backup triggers worker-baseline (invoking cargo build in clone).
    let backup = root.join("target/verus-mutants/in-place-original.json");
    let saved_backup = fs::read(&backup).expect("read backup");
    fs::remove_file(&backup).expect("clear backup");
    fs::write(
        folder.join(format!("{rust_id}.scope.json")),
        br#"{"unit":[],"property":[]}"#,
    )
    .expect("seed scope");
    fs::write(folder.join("invoked"), "").expect("reset log");
    oracle_with(
        &worker_ctx,
        &worker_auto,
        cargo,
        verifier,
        None,
        &mut Vec::new(),
    )
    .expect_err("worker-auto baseline must build target in worker clone");
    assert_eq!(
        fs::read_to_string(folder.join("invoked"))
            .expect("invoked log")
            .trim_end(),
        "cargo"
    );
    // Active backup under worker-auto and explicit worker-mutant both dispatch to mutant check.
    fs::write(&backup, &saved_backup).expect("restore backup");
    for req in [&worker_auto, &worker_mutant] {
        fs::write(folder.join("invoked"), "").expect("reset log");
        oracle_with(&worker_ctx, req, cargo, verifier, None, &mut Vec::new())
            .expect_err("worker mutant invokes cargo");
        assert_eq!(
            fs::read_to_string(folder.join("invoked"))
                .expect("invoked log")
                .trim_end(),
            "cargo"
        );
    }
    fs::remove_file(folder.join(format!("{rust_id}.scope.json"))).expect("clean scope");
}

/// Exercise `exec` structural type rejection through `oracle_with` and `corroborate`.
fn structure_oracle(root: &Path, folder: &Path, cargo: &Path, existing: &Campaign) {
    use super::{corroborate, harness::package_id};
    use std::{env, ffi::OsString};
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("demo manifest");
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .expect("demo lock");
    let mut item = existing.selected.first().expect("proof challenge").clone();
    item.candidate.id =
        MutantId::try_new("VM-structure".to_owned()).expect("valid fixture mutant ID");
    item.candidate.campaign = MutationCampaign::Exec;
    let mut campaign = Campaign {
        root: existing.root.clone(),
        tree: existing.tree.clone(),
        output: existing.output.clone(),
        selected: vec![item.clone()],
    };
    campaign.selected.extend(existing.selected.iter().cloned());
    fs::write(
        folder.join("campaign.json"),
        serde_json::to_vec(&campaign).expect("campaign json"),
    )
    .expect("write campaign");
    let real_cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let pkg_id = package_id(root, Path::new(&real_cargo), "demo").expect("demo package id");
    let record = json!({
        "reason": "compiler-message",
        "package_id": pkg_id,
        "manifest_path": root.join("Cargo.toml"),
        "target": {"name": item.target_name, "kind": [item.target_kind]},
        "message": {
            "level": "error",
            "message": "mismatched types",
            "code": {"code": "E0308"},
            "spans": [{
                "file_name": item.candidate.file,
                "byte_start": *item.candidate.substitution.span().start(),
                "byte_end": item.candidate.substitution.span().start().checked_add(item.candidate.substitution.replacement().len()).expect("bounded"),
                "is_primary": true,
                "expansion": null
            }]
        }
    });
    let json_line = serde_json::to_string(&record).expect("diagnostic json");
    let verifier = folder.join("structure_verifier");
    write_test_executable(
        &verifier,
        &format!(
            "#!/bin/sh\necho structure_verifier >> '{}'\nif [ \"$RTI_VERUS_PHYSICAL_DIAGNOSTICS\" = 1 ]; then\n  printf '%s\\n' '{json_line}'\n  exit 101\nfi\nprintf 'error[E0308]: mismatched types\\n' >&2\nexit 101\n",
            folder.join("invoked").display()
        ),
    )
    .expect("structure verifier script");
    fs::write(folder.join("invoked"), "").expect("reset log");
    let structure_request =
        super::OracleRequest::parse("mutant", "VM-structure").expect("valid oracle request");
    oracle_with(
        folder,
        &structure_request,
        cargo,
        &verifier,
        None,
        &mut Vec::new(),
    )
    .expect("structural rejection skips runtime harness and exits cleanly");
    let calls = fs::read_to_string(folder.join("invoked")).expect("invoked log");
    assert!(calls.lines().all(|line| line == "structure_verifier"));
    assert_ne!(calls, "");
    let structure_id = MutantId::try_new(String::from("VM-structure")).expect("valid mutant ID");
    let observed = corroborate(folder, &structure_id, &json!({"outcome": "survived"}))
        .expect("structural rejection corroborates with survived outcome");
    assert_eq!(observed.evidence, CheckEvidence::Structure);
}

/// Verify parallel dispatch emits `parallel.json`, exact worker env/cwd, zero live edits,
/// and falls back cleanly to serial execution when ancestor Cargo config is detected.
pub(super) fn parallel_dispatch_results(name: &str) {
    let dir = tempfile::tempdir().expect("parallel dispatch fixture");
    let physical = dir.path().canonicalize().expect("physical checkout");
    let first = challenge(&format!("{name}1"));
    let second = challenge(&format!("{name}2"));
    let selected = [first, second];
    let folder = dir.path().join("parallel-run");
    fs::create_dir_all(&folder).expect("parallel run dir");
    let tree = GitTreeId::try_new("0".repeat(40)).expect("fixture tree ID");
    Journal::create(&folder, &tree).expect("journal");
    let expected_dir = folder.canonicalize().expect("canon run dir");
    let expected_target = physical.join("target");
    let schema_ver: u64 = 1;
    let jobs_expected: u64 = 4;
    let workers_expected: u64 = 2;
    let stub = Stub(dir.path(), |command: &mut Command, edits: &[Edit]| {
        assert!(
            edits.is_empty(),
            "parallel dispatch must never declare live working-tree edits"
        );
        let args: Vec<&OsStr> = command.get_args().collect();
        assert_eq!(args, [OsStr::new("__parallel"), expected_dir.as_os_str()]);
        assert_eq!(command.get_current_dir(), Some(physical.as_path()));
        for (key, expected) in [
            ("CARGO_TARGET_DIR", expected_target.as_os_str()),
            ("CARGO_BUILD_BUILD_DIR", expected_target.as_os_str()),
            ("RTI_RUN_DIR", expected_dir.as_os_str()),
            ("RTI_VERUS_THREADS", OsStr::new("4")),
        ] {
            assert!(
                command
                    .get_envs()
                    .any(|(actual, value)| actual == key && value == Some(expected)),
                "missing or mismatched env {key}"
            );
        }
        let plan: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join("parallel.json")).expect("parallel.json"))
                .expect("parse parallel.json");
        assert_eq!(plan.get("jobs"), Some(&json!(jobs_expected)));
        assert_eq!(plan.get("workers"), Some(&json!(workers_expected)));
        assert_eq!(plan.get("verus_threads"), Some(&json!(workers_expected)));
        assert_eq!(plan.get("target"), Some(&json!(expected_target)));
        let ctx: Campaign =
            serde_json::from_slice(&fs::read(folder.join("campaign.json")).expect("campaign"))
                .expect("parse campaign");
        let mut rows = Vec::new();
        for item in &selected {
            receipt(
                &ctx,
                item,
                CheckEvidence::Open,
                json!({"source":"parallel"}),
            )
            .expect("record parallel receipt");
            rows.push(json!({"mutant": item.candidate, "outcome": "survived"}));
        }
        Ok(output(
            1,
            &json!({"schema_version": schema_ver, "results": rows}),
        ))
    });
    let mut observations = Vec::new();
    run(
        &stub,
        &dir.path().join("target"),
        &folder,
        &selected,
        NonZeroUsize::new(4),
        &mut observations,
    )
    .expect("parallel dispatch succeeds");
    assert_eq!(observations.len(), 2);
    let journal_text = fs::read_to_string(folder.join("events.jsonl")).expect("events");
    assert!(journal_text.contains("parallel_plan_selected"));

    // Ancestor `.cargo/config.toml` above `source_root` triggers serial fallback + journal event.
    let nested_root = dir.path().join("parent/repo");
    fs::create_dir_all(dir.path().join("parent/.cargo")).expect("parent .cargo");
    fs::write(
        dir.path().join("parent/.cargo/config.toml"),
        "[build]\njobs = 1\n",
    )
    .expect("ancestor config");
    fs::create_dir_all(&nested_root).expect("nested repo");
    let fb_dir = nested_root.join("fb-run");
    fs::create_dir_all(&fb_dir).expect("fb dir");
    Journal::create(&fb_dir, &tree).expect("fb journal");
    let fb_stub = Stub(&nested_root, |command: &mut Command, edits: &[Edit]| {
        assert_eq!(
            edits.len(),
            2,
            "serial fallback must declare live edits for both mutants"
        );
        let args: Vec<&OsStr> = command.get_args().collect();
        assert!(args.contains(&OsStr::new("--in-place")));
        assert!(args.windows(2).any(|pair| pair == ["--jobs", "1"]));
        assert!(
            !fb_dir.join("parallel.json").exists(),
            "serial fallback must not write parallel.json"
        );
        let ctx: Campaign =
            serde_json::from_slice(&fs::read(fb_dir.join("campaign.json")).expect("fb campaign"))
                .expect("parse fb campaign");
        let mut rows = Vec::new();
        for item in &selected {
            receipt(
                &ctx,
                item,
                CheckEvidence::Open,
                json!({"source":"fallback"}),
            )
            .expect("record fallback receipt");
            rows.push(json!({"mutant": item.candidate, "outcome": "survived"}));
        }
        Ok(output(
            1,
            &json!({"schema_version": schema_ver, "results": rows}),
        ))
    });
    let mut fb_obs = Vec::new();
    run(
        &fb_stub,
        &nested_root.join("target"),
        &fb_dir,
        &selected,
        NonZeroUsize::new(4),
        &mut fb_obs,
    )
    .expect("serial fallback succeeds");
    assert_eq!(fb_obs.len(), 2);
    let fb_journal = fs::read_to_string(fb_dir.join("events.jsonl")).expect("fb events");
    assert!(fb_journal.contains("parallel_fallback_serial"));
    assert!(fb_journal.contains("ancestor_cargo_config"));
}
