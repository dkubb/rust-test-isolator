//! Shared test configuration and mutation-runner controls.
#![expect(
    clippy::expect_used,
    reason = "a failed fixture prerequisite or unexpected outcome must fail its test"
)]
#![expect(
    clippy::redundant_pub_crate,
    reason = "sibling mutation fixtures share the same controlled supervisor and candidate identity"
)]
use proptest::test_runner::{Config, FileFailurePersistence};

/// Persist replay seeds at the checkout's one declared property-test output.
pub(crate) fn cases(cases: u32) -> Config {
    Config {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
            "proptest-regressions/lib.txt",
        ))),
        ..Config::default()
    }
}

/// Subprocess probe invoked via `--exact --ignored` by `preflight` tests.
#[test]
#[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
fn assert_preflight_matches_expected() {
    use crate::discovery::preflight;
    use std::env;
    let expected =
        PathBuf::from(env::var_os("RTI_TEST_PREFLIGHT_EXPECTED").expect("expected path"));
    assert_eq!(preflight().expect("preflight ok"), expected);
}

/// Subprocess probe invoked via `--exact --ignored` by `preflight` missing-runner tests.
#[test]
#[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
fn assert_preflight_reports_missing() {
    use crate::discovery::{DiscoveryError, preflight};
    let err = preflight().expect_err("missing runner must fail");
    assert!(matches!(
        err,
        DiscoveryError::RunnerNotFound { explicit: false, path }
            if path == Path::new("cargo-verus-mutants")
    ));
}

use super::{Edit, RunnerAction, Supervision, diagnostic, inventory, runner};
use crate::checkout::{CheckoutError, GitTreeId};
use crate::mutation::{Candidate, Challenge, MutantId, MutationCampaign};
use crate::workspace::{SourcePath, TargetKind};
use crate::{EditSpan, SourceSubstitution};
use serde_json::{Value, json};
use std::{
    env::current_exe,
    fs,
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf, absolute},
    process::{Command, ExitStatus, Output},
    sync::{Arc, OnceLock},
};
/// Substitute a deterministic fork command while the real adapter validates its configuration and outputs.
#[expect(
    clippy::field_scoped_visibility_modifiers,
    reason = "sibling workflow fixtures inject the controlled child process"
)]
pub(crate) struct Stub<'source, F>(pub(crate) &'source Path, pub(crate) F);
impl<F: Fn(&mut Command, &[Edit]) -> Result<Output, CheckoutError>> Supervision for Stub<'_, F> {
    fn source_root(&self) -> &Path {
        self.0
    }
    fn source_tree(&self) -> &GitTreeId {
        static TREE: OnceLock<GitTreeId> = OnceLock::new();
        TREE.get_or_init(|| {
            GitTreeId::try_new("0".repeat(40)).expect("canonical fixture source tree ID")
        })
    }
    fn invoke_mutator(
        &self,
        command: &mut Command,
        edits: &[Edit],
    ) -> Result<Output, CheckoutError> {
        self.1(command, edits)
    }
}

/// A completed child output from our fork stand-in.
pub(crate) fn output(code: i32, json: &Value) -> Output {
    Output {
        status: ExitStatus::from_raw(code.checked_mul(256).expect("fixture status")),
        stdout: serde_json::to_vec(json).expect("JSON"),
        stderr: b"sample fork error".to_vec(),
    }
}

/// Build the same Rust replacement for a generated function and byte range.
pub(crate) fn challenge(name: &str) -> Challenge {
    use crate::workspace::{PackageName, TargetName};
    Challenge {
        candidate: Candidate {
            id: MutantId::try_new(format!("VM-{name}")).expect("valid fixture mutant ID"),
            package: PackageName::try_new("demo".to_owned()).expect("valid fixture package"),
            campaign: MutationCampaign::Rust,
            file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid fixture source path"),
            function: Some(name.into()),
            substitution: Arc::new(
                SourceSubstitution::try_new(
                    EditSpan::try_new(1, 2).expect("valid fixture span"),
                    ">".into(),
                    ">=".into(),
                )
                .expect("valid fixture substitution"),
            ),
        },
        external_property: None,
        external_unit: None,
        target_name: TargetName::try_new("demo".to_owned()).expect("valid fixture target"),
        target_kind: TargetKind::Lib,
        unit_prefixes: Vec::new(),
        property_prefixes: Vec::new(),
        verus_verified: false,
    }
}

/// Verify complete inventory transfer and show the actual failed command diagnostic.
pub(super) fn discovery(name: &str) {
    let area = Path::new("target");
    fs::create_dir_all(area).expect("fixture area");
    let dir = tempfile::tempdir_in(area).expect("fixture");
    let relative = area.join(dir.path().file_name().expect("fixture name"));
    let actual_root = relative.canonicalize().expect("fixture root");
    let item = challenge(name);
    for mode in ["ok", "failed", "invalid-json", "duplicate"] {
        let stub = Stub(&relative, |command: &mut Command, edits: &[Edit]| {
            assert!(edits.is_empty());
            assert_eq!(command.get_current_dir(), Some(actual_root.as_path()));
            let args = command.get_args().collect::<Vec<_>>();
            assert_eq!(
                Path::new(args.get(2).expect("manifest argument")),
                actual_root
            );
            let file = Path::new(args.get(4).expect("configuration argument"));
            assert!(file.starts_with(&actual_root));
            let config = fs::read_to_string(file).expect("read config");
            assert!(config.contains("cargo") && config.contains("__oracle"));
            assert_eq!(args.first().expect("verb"), &"list");
            Ok(match mode {
                "ok" => output(0, &json!([item.candidate])),
                "failed" => output(2, &json!("sample stdout")),
                "invalid-json" => Output {
                    stdout: b"truncated".to_vec(),
                    ..output(0, &Value::Null)
                },
                _ => output(0, &json!([item.candidate, item.candidate])),
            })
        });
        let result = inventory(&stub);
        if mode == "ok" {
            assert_eq!(
                result
                    .expect("valid inventory")
                    .first()
                    .expect("selected candidate")
                    .id,
                item.candidate.id
            );
        } else if mode == "failed" {
            let failure = result.expect_err("failed native command");
            assert!(failure.to_string().starts_with("listing mutants: "));
            assert!(matches!(
                failure,
                super::DiscoveryError::ListingFailed { diagnostic }
                    if diagnostic.contains("status exit status: 2\nstdout:\n")
                        && diagnostic.contains("\nstderr:\nsample fork error")
                        && diagnostic.contains("sample stdout")
            ));
        } else if mode == "invalid-json" {
            let failure = result.expect_err("invalid native JSON");
            assert!(
                failure
                    .to_string()
                    .starts_with("parsing mutant inventory: ")
            );
            assert!(matches!(
                failure,
                super::DiscoveryError::InventoryParse { diagnostic, source }
                    if diagnostic.contains("truncated")
                        && diagnostic.contains("sample fork error")
                        && !source.to_string().is_empty()
            ));
        } else {
            assert!(matches!(
                result.expect_err("duplicate inventory must fail"),
                super::DiscoveryError::DuplicateInventoryEntry { id }
                    if id == item.candidate.id
            ));
        }
    }
}

/// Compare the real checkout port's tree and command result with an independently prepared fixture.
pub(super) fn real_checkout(name: &str) {
    use crate::checkout::Checkout;
    let dir = tempfile::tempdir().expect("checkout directory");
    let root = dir.path().canonicalize().expect("physical checkout");
    for args in [vec!["init", "-q"], vec!["config", "core.filemode", "false"]] {
        assert!(
            Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .expect("prepare Git")
                .success()
        );
    }
    fs::write(root.join("input"), name).expect("working input");
    assert!(
        Command::new("git")
            .current_dir(&root)
            .args(["add", "input"])
            .status()
            .expect("stage input")
            .success()
    );
    let expected = Command::new("git")
        .current_dir(&root)
        .arg("write-tree")
        .output()
        .expect("reference tree");
    let checkout = Checkout::capture(&root, Path::new("target"), &[]).expect("capture checkout");
    assert_eq!(Supervision::source_root(&checkout), root);
    assert_eq!(
        Supervision::source_tree(&checkout).as_inner(),
        String::from_utf8(expected.stdout).expect("Git tree").trim()
    );
    let output =
        Supervision::invoke_mutator(&checkout, Command::new("printf").arg("%s").arg(name), &[])
            .expect("supervised command");
    assert!(output.status.success());
    assert_eq!(output.stdout, name.as_bytes());
}

/// Check executable path semantics with a caller directory distinct from the checkout.
pub(super) fn program(name: &str) {
    use core::num::NonZeroUsize;
    use std::ffi::OsStr;

    let dir = tempfile::tempdir().expect("workspace");
    let root = dir.path();
    let config = root.join("check.toml");
    let relative = Path::new("executables").join(name);
    for (requested, expected) in [
        (None, PathBuf::from("cargo-verus-mutants")),
        (Some(name.into()), PathBuf::from(name)),
        (
            Some(relative.clone().into_os_string()),
            absolute(&relative).expect("caller-relative binary"),
        ),
    ] {
        for (action, expected_arg) in [(RunnerAction::List, "list"), (RunnerAction::Run, "run")] {
            let command = runner(root, action, &config, requested.clone(), None)
                .expect("build native command");
            assert_eq!(command.get_program(), expected.as_os_str());
            assert_eq!(command.get_current_dir(), Some(root));
            assert!(
                !command
                    .get_envs()
                    .any(|(key, _)| key == OsStr::new("RTI_VERUS_THREADS"))
            );
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                [
                    expected_arg.as_ref(),
                    "--manifest-path".as_ref(),
                    root.as_os_str(),
                    "--config".as_ref(),
                    config.as_os_str(),
                    "--json".as_ref()
                ]
            );
        }
        let capped = runner(
            root,
            RunnerAction::Run,
            &config,
            requested,
            NonZeroUsize::new(3),
        )
        .expect("build capped command");
        assert!(capped.get_envs().any(|(key, val)| {
            key == OsStr::new("RTI_VERUS_THREADS") && val == Some(OsStr::new("3"))
        }));
    }
}

/// Check configuration transfer and the two callback identities against a real TOML file.
pub(super) fn configuration(name: &str) {
    let dir = tempfile::tempdir().expect("project");
    let source = dir.path().join(".verus-mutants.toml");
    fs::write(
        &source,
        format!(
            "[project]\ninclude_packages = [\"{name}\"]\n\
             [verification]\n\
             baseline_command = [\"custom-baseline\"]\n\
             command = [\"custom-command\"]\n\
             redundancy_command = [\"custom-redundancy\"]\n"
        ),
    )
    .expect("project config");
    let root = dir.path().canonicalize().expect("physical project path");
    let stub = Stub(&root, |command: &mut Command, edits: &[Edit]| {
        assert!(edits.is_empty());
        let config_arg = command.get_args().nth(4).expect("configuration argument");
        let file = Path::new(config_arg);
        let evidence = file.parent().expect("runner evidence directory");
        assert_eq!(file.file_name().expect("configuration name"), "runner.toml");
        assert_eq!(evidence.parent(), Some(root.join("target/rti").as_path()));
        let original = fs::read_to_string(file).expect("config bytes");
        let config: toml::Table = original.parse().expect("config TOML");
        let value = serde_json::to_value(config).expect("config fields");
        assert_eq!(
            value.pointer("/project/include_packages"),
            Some(&json!([name]))
        );
        assert_eq!(
            value.pointer("/rust_mutants/inventory_command"),
            Some(&json!([
                "cargo",
                "mutants",
                "--workspace",
                "--all-features",
                "--list",
                "--json"
            ]))
        );
        for (pointer, phase, key) in [
            ("/verification/baseline_command", "baseline", "{package}"),
            ("/verification/command", "mutant", "{id}"),
            ("/verification/redundancy_command", "mutant", "{id}"),
            ("/rust_mutants/oracle/command", "auto", "{package}"),
        ] {
            let exe = current_exe().expect("current executable");
            assert_eq!(
                value.pointer(pointer),
                Some(&json!([exe, "__oracle", evidence, phase, key]))
            );
        }
        Ok(output(0, &json!([])))
    });
    assert_eq!(inventory(&stub).expect("configured inventory"), []);
    fs::write(source, "[operator_oracles]\nadd = ['custom']\n").expect("overridden oracle");
    let error = inventory(&stub).expect_err("unsupported configured oracle");
    assert_eq!(
        error.to_string(),
        "custom operator_oracles campaigns need an explicit RTI evidence adapter"
    );
    assert!(matches!(
        error,
        super::DiscoveryError::CustomCampaignAdapter {
            key: super::CustomCampaignKey::OperatorOracles
        }
    ));
}

/// Preserve exact stream boundaries even when the child omits a trailing newline.
pub(super) fn streams(out: &str, err: &str, code: i32) {
    let response = Output {
        status: ExitStatus::from_raw(code.checked_mul(256).expect("fixture exit status")),
        stdout: out.as_bytes().to_vec(),
        stderr: err.as_bytes().to_vec(),
    };
    assert_eq!(
        diagnostic(&response),
        format!("status exit status: {code}\nstdout:\n{out}\nstderr:\n{err}")
    );
}
