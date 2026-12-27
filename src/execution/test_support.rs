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
    Campaign, Challenge, CheckEvidence, Edit, Journal, Observation, auto_candidate, oracle,
    oracle_with, receipt, run,
};
use crate::checkout::GitTreeId;
pub(super) use crate::discovery::test_support::cases;
use crate::discovery::test_support::{Stub, challenge, output};
use crate::mutation::{MutantId, MutationCampaign};
use crate::workspace::SourcePath;
use core::slice;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Command,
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
        Journal::create(&folder, &"0".repeat(40)).expect("journal");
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
            assert_eq!(edit.substitution.original().as_slice(), b">");
            assert_eq!(edit.substitution.replacement().as_slice(), b">=");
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
        let actual = run(
            &stub,
            &configured,
            &folder,
            slice::from_ref(&item),
            &mut items,
        );
        if matches!(mode, "open" | "proof") {
            actual.expect("complete expected result");
            assert_eq!(items.len(), 1);
            assert_eq!(items.first().expect("entry").id, item.candidate.id);
        } else {
            assert!(actual.is_err(), "{mode}");
            assert!(items.is_empty(), "{mode}");
        }
    }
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
        Journal::create(&folder, &"0".repeat(40)).expect("original");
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
            &mut retained,
        )
        .expect_err("run incomplete")
        .to_string();
        let [before, failed, after] = selected.each_ref();
        if duplicate {
            assert!(retained.is_empty() && error.contains("duplicate"));
        } else {
            assert!(
                error.contains(failed.candidate.id.as_inner())
                    && error.contains("infrastructure-failure")
            );
            assert_eq!(
                retained.iter().map(|row| &row.id).collect::<Vec<_>>(),
                [&before.candidate.id, &after.candidate.id]
            );
        }
    }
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
    Journal::create(&folder, tree.as_inner()).expect("journal");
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
            "package" => other.candidate.package = "another".into(),
            "campaign" => other.candidate.campaign = MutationCampaign::Exec,
            "file" => {
                other.candidate.file =
                    SourcePath::try_new("src/main.rs".to_owned()).expect("fixture path");
            }
            "fragment" => other.candidate.original = "!".into(),
            "patch" => other.candidate.replacement = "<".into(),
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
            chosen.expect_err("identity must be unique");
        }
    }
    for unrelated in ["src/missing.rs", "src"] {
        fs::write(
            &backup,
            serde_json::to_vec(&json!({"original":"a>b","file":unrelated})).expect("JSON"),
        )
        .expect("replace recovery record");
        assert_eq!(
            auto_candidate(&campaign, "demo")
                .expect_err("source is outside the campaign selection")
                .to_string(),
            "active Rust edit does not match the selection"
        );
    }
    fs::write(
        &backup,
        serde_json::to_vec(&json!({"original":"a>b","file":item.candidate.file})).expect("JSON"),
    )
    .expect("restore valid recovery record");
    let fake = |tool: &str, body: &str| -> PathBuf {
        let path = folder.join(tool);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\necho {tool} >> '{}'\n{body}\n",
                folder.join("invoked").display()
            ),
        )
        .expect("fixture executable");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("enable executable");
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
    for (phase, key) in [
        ("baseline", "other"),
        ("mutant", "missing"),
        ("unknown", "demo"),
    ] {
        assert!(oracle(&folder, phase, key).is_err());
    }
    for (phase, key, tool) in [
        ("mutant", "VM-proof", "verifier"),
        ("mutant", "VM-plain-verin", "cargo"),
        ("baseline", "demo", "verifier"),
        ("auto", "demo", "cargo"),
    ] {
        fs::write(folder.join("invoked"), "").expect("reset tool log");
        oracle_with(&folder, phase, key, &cargo, &verifier, &mut Vec::new())
            .expect_err("controlled subprocess failure");
        assert_eq!(
            fs::read_to_string(folder.join("invoked"))
                .expect("invocation log")
                .trim_end(),
            tool
        );
    }
    let events = fs::read_to_string(folder.join("events.jsonl")).expect("observed journal");
    let verification = events
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("journal event"))
        .filter(|event| {
            event["kind"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("verification_"))
        })
        .collect::<Vec<_>>();
    let [mutant_start, mutant_end, original_start, original_end]: [serde_json::Value; 4] =
        verification
            .try_into()
            .expect("expected two events per verifier invocation");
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
    structure_oracle(root, &folder, &cargo, &campaign);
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
                "byte_start": item.candidate.start,
                "byte_end": item.candidate.start.checked_add(item.candidate.replacement.len()).expect("bounded"),
                "is_primary": true,
                "expansion": null
            }]
        }
    });
    let json_line = serde_json::to_string(&record).expect("diagnostic json");
    let verifier = folder.join("structure_verifier");
    fs::write(
        &verifier,
        format!(
            "#!/bin/sh\necho structure_verifier >> '{}'\nif [ \"$RTI_VERUS_PHYSICAL_DIAGNOSTICS\" = 1 ]; then\n  printf '%s\\n' '{json_line}'\n  exit 101\nfi\nprintf 'error[E0308]: mismatched types\\n' >&2\nexit 101\n",
            folder.join("invoked").display()
        ),
    )
    .expect("structure verifier script");
    fs::set_permissions(&verifier, fs::Permissions::from_mode(0o700)).expect("chmod");
    fs::write(folder.join("invoked"), "").expect("reset log");
    oracle_with(
        folder,
        "mutant",
        "VM-structure",
        cargo,
        &verifier,
        &mut Vec::new(),
    )
    .expect("structural rejection skips runtime harness and exits cleanly");
    let calls = fs::read_to_string(folder.join("invoked")).expect("invoked log");
    assert!(calls.lines().all(|line| line == "structure_verifier"));
    assert_ne!(calls, "");
    let observed = corroborate(folder, "VM-structure", &json!({"outcome": "survived"}))
        .expect("structural rejection corroborates with survived outcome");
    assert_eq!(observed.evidence, CheckEvidence::Structure);
}
