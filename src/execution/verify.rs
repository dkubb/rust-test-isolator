//! Recheck each selected Cargo target while reusing the dependencies of its normal Verus build.

use super::{
    Campaign, Challenge, ExecutionError,
    compiler::{has_type_rejection_line, type_rejection},
    harness::package_id,
    receipt,
};
use crate::CheckEvidence;
use crate::workspace::TargetKind;
use core::result::Result as ParseResult;
use serde_json::json;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitCode};

/// Exit status from Cargo when the selected compilation fails.
const CARGO_BUILD_FAILED: i32 = 101;

/// Outcome of verifying one selected Cargo target with Verus.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TargetOutcome {
    /// Verification passed and runtime suites should execute next.
    RunTests,
    /// Compilation structurally rejected the mutant and recorded its receipt.
    StructureRejected,
}

/// Cargo-verus uses CARGO for metadata and compilation. Only the selected root
/// gets a rustc display option; dependencies keep their regular fingerprints.
///
/// # Errors
///
/// Returns [`ExecutionError`] if the worker arguments, environment, or Cargo subprocess are unavailable.
#[inline]
pub fn verus_cargo_proxy<Arguments>(mut args: Arguments) -> Result<ExitCode, ExecutionError>
where
    Arguments: Iterator<Item = OsString>,
{
    let operation = args
        .next()
        .ok_or(ExecutionError::MissingInnerCargoCommand)?;
    let real = env::var_os("RTI_ORIGINAL_CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let mut command = Command::new(&real);
    let flags = |name: &str| env::var(name).map_err(ExecutionError::from);
    forward(
        &mut command,
        operation,
        args,
        &real,
        flags,
        env::var_os("RTI_VERUS_REFRESH"),
    )
}

/// Translate only the selected target's Cargo build to a single-target rustc invocation.
fn forward(
    command: &mut Command,
    operation: OsString,
    args: impl Iterator<Item = OsString>,
    real: &OsString,
    flag: impl Fn(&str) -> Result<String, ExecutionError>,
    refresh: Option<OsString>,
) -> Result<ExitCode, ExecutionError> {
    command
        .env_remove("RTI_VERUS_CARGO_PROXY")
        .env_remove("RTI_VERUS_CAP_LINTS")
        .env_remove("RTI_VERUS_REFRESH")
        .env_remove("RTI_VERUS_PHYSICAL_DIAGNOSTICS")
        .env_remove("RTI_VERUS_WIDTH")
        .env_remove("RTI_VERUS_TARGET_NAME")
        .env_remove("RTI_ORIGINAL_CARGO")
        .env("CARGO", real);
    match operation.to_str() {
        Some("build") => {
            command.arg("rustc").args(args);
            let target = flag("RTI_VERUS_CARGO_PROXY")?;
            match TargetKind::parse(&target) {
                Ok(
                    TargetKind::Lib
                    | TargetKind::ProcMacro
                    | TargetKind::Rlib
                    | TargetKind::Staticlib
                    | TargetKind::Cdylib
                    | TargetKind::Dylib,
                ) => {
                    command.arg("--lib");
                }
                Ok(TargetKind::Bin) => {
                    command.arg("--bin").arg(flag("RTI_VERUS_TARGET_NAME")?);
                }
                Err(_) => return Err(ExecutionError::UnsupportedVerusTarget { target }),
            }
            command
                .args(["--", "--diagnostic-width"])
                .arg(flag("RTI_VERUS_WIDTH")?);
            if matches!(flag("RTI_VERUS_CAP_LINTS").as_deref(), Ok("1")) {
                command.args(["--cap-lints", "allow"]);
            }
            if matches!(flag("RTI_VERUS_PHYSICAL_DIAGNOSTICS").as_deref(), Ok("1")) {
                command.arg("--remap-path-scope=macro,coverage,debuginfo,object");
            }
            if let Some(directory) = refresh {
                let mut argument = OsString::from("--remap-path-prefix=");
                argument.push(&directory);
                argument.push("=");
                argument.push(directory);
                command.arg(argument);
            }
        }
        Some("metadata") => {
            command.arg(operation).args(args);
        }
        _ => {
            return Err(ExecutionError::UnexpectedCargoVerusOperation {
                operation: operation.to_string_lossy().into_owned(),
            });
        }
    }
    let status = command.status()?;
    Ok(ExitCode::from(u8::try_from(
        status.code().ok_or(ExecutionError::CargoInterrupted)?,
    )?))
}

/// The selected target runs after its dependencies and emits the last verification summary.
fn final_summary(log: &str) -> Option<(usize, usize)> {
    let line = log
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("verification results:: "))?;
    let (verified, errors) = line.split_once(" verified, ")?;
    Some((
        verified.parse().ok()?,
        errors.strip_suffix(" errors")?.parse().ok()?,
    ))
}

/// Attribute a negative summary only when the verifier reports an obligation failure without crashing.
fn failed_obligation(stdout: &str, stderr: &str, cargo_target: &str) -> bool {
    if stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim_start)
        .any(|line| {
            line == "Cargo was interrupted"
                || line.starts_with("fatal runtime error:")
                || (line.starts_with("process didn't exit successfully:")
                    && !line.ends_with("` (exit status: 1)"))
                || (line.starts_with("thread '") && line.contains("panicked at "))
        })
    {
        return false;
    }
    let failed = matches!(final_summary(stdout), Some((_, 1..)));
    let mut found = false;
    let mut attributed = false;
    for line in stderr.lines().filter(|line| line.starts_with("error")) {
        let Some(message) = line.strip_prefix("error: ") else {
            return false;
        };
        match message {
            "postcondition not satisfied"
            | "precondition not satisfied"
            | "requires not satisfied"
            | "constructed value may fail to meet its declared type invariant"
            | "invariant not satisfied before loop"
            | "invariant not satisfied at end of loop body"
            | "loop invariant not satisfied"
            | "assertion failed"
            | "assertion failure"
            | "decreases not satisfied"
            | "possible division by zero"
            | "possible arithmetic underflow/overflow"
            | "possible bit shift underflow/overflow"
            | "possible array index out of bounds" => found = true,
            text if text.starts_with("aborting due to ") => {}
            text => {
                let Some(suffix) = text.strip_prefix(cargo_target) else {
                    return false;
                };
                if attributed || (!suffix.is_empty() && !suffix.starts_with(" due to ")) {
                    return false;
                }
                attributed = true;
            }
        }
    }
    failed && found && attributed
}

/// Prepare the proxied `cargo verus build` command for one target verification.
fn verus_command(
    campaign: &Campaign,
    item: &Challenge,
    mutant: bool,
    verifier: &Path,
    cargo: &OsString,
    marker: &Path,
) -> Result<Command, ExecutionError> {
    let mut command = Command::new(verifier);
    command
        .current_dir(&campaign.root)
        .args([
            "verus",
            "build",
            "--locked",
            "--all-features",
            "-p",
            item.candidate.package.as_inner(),
        ])
        .env("CARGO", env::current_exe()?)
        .env("RTI_ORIGINAL_CARGO", cargo)
        .env_remove("RTI_VERUS_PHYSICAL_DIAGNOSTICS")
        .env("RTI_VERUS_CARGO_PROXY", item.target_kind.as_str())
        .env("RTI_VERUS_TARGET_NAME", item.target_name.as_inner())
        .env("CARGO_TERM_COLOR", "never")
        .env("RTI_VERUS_WIDTH", "90")
        .env("RTI_VERUS_REFRESH", marker);
    if mutant {
        command.env("RTI_VERUS_CAP_LINTS", "1");
    } else {
        command.env_remove("RTI_VERUS_CAP_LINTS");
    }
    Ok(command)
}

/// Verify the selected target and retain a proof or structural failure for attribution.
pub(super) fn target(
    campaign: &Campaign,
    item: &Challenge,
    mutant: bool,
    verifier: &Path,
    output: &mut impl Write,
) -> Result<TargetOutcome, ExecutionError> {
    let key = if mutant {
        item.candidate.id.as_inner().clone()
    } else {
        format!(
            "baseline.{}.{}.{}",
            item.candidate.package, item.target_kind, item.target_name
        )
    };
    let path = campaign.output.join(format!("{key}.verus.log"));
    let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    // Warm Cargo skips verifier output. Recompile the selected crate after its dependencies
    // with an unused directory mapped to itself, preserving dependency fingerprints.
    let marker = tempfile::Builder::new()
        .prefix("verify-")
        .tempdir_in(&campaign.output)?;
    let mut command = verus_command(campaign, item, mutant, verifier, &cargo, marker.path())?;
    let result = command.output()?;
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr),
    );
    fs::write(&path, &log)?;
    if !result.status.success() {
        output.write_all(log.as_bytes())?;
        if mutant {
            let kind = if item.target_kind == TargetKind::Bin {
                format!("bin \"{}\"", item.target_name)
            } else {
                "lib".to_owned()
            };
            let cargo_target = format!("could not compile `{}` ({kind})", item.candidate.package);
            let stdout = String::from_utf8_lossy(&result.stdout);
            let stderr = String::from_utf8_lossy(&result.stderr);
            if result.status.code() == Some(CARGO_BUILD_FAILED) {
                if failed_obligation(&stdout, &stderr, &cargo_target) {
                    receipt(
                        campaign,
                        item,
                        CheckEvidence::Proof,
                        json!({"verifier_log":path}),
                    )?;
                    return Err(ExecutionError::VerusVerificationFailed { key });
                }
                if has_type_rejection_line(&stderr) {
                    let physical = command
                        .arg("--message-format=json")
                        .env("RTI_VERUS_PHYSICAL_DIAGNOSTICS", "1")
                        .output()?;
                    let diagnostics = String::from_utf8(physical.stdout)?;
                    let records = diagnostics
                        .lines()
                        .filter(|line| !line.starts_with("verification results:: "))
                        .map(serde_json::from_str)
                        .collect::<ParseResult<Vec<_>, _>>()?;
                    let rejection = if physical.status.code() == Some(CARGO_BUILD_FAILED) {
                        type_rejection(&campaign.root, item, &records, || {
                            package_id(
                                &campaign.root,
                                Path::new(&cargo),
                                item.candidate.package.as_inner(),
                            )
                        })?
                    } else {
                        None
                    };
                    if let Some(reason) = rejection {
                        receipt(campaign, item, CheckEvidence::Structure, reason)?;
                        return Ok(TargetOutcome::StructureRejected);
                    }
                }
            }
            return Err(ExecutionError::UnattributedVerusFailure { key });
        }
        return Err(ExecutionError::VerusVerificationFailed { key });
    }
    if !matches!(
        final_summary(&String::from_utf8_lossy(&result.stdout)),
        Some((1.., 0))
    ) {
        return Err(ExecutionError::NoPositiveVerificationSummary { key });
    }
    output.write_all(log.as_bytes())?;
    Ok(TargetOutcome::RunTests)
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "failed fixture setup or execution must fail this test"
    )]
    //! Real process exit codes and verifier output, with injected tools and no workspace writes.
    use super::{
        Campaign, Challenge, ExitCode, OsString, Path, TargetOutcome, forward, package_id, target,
    };
    use crate::execution::Candidate;
    use crate::test_support::write_test_executable;
    use core::iter;
    use std::{fs, process::Command};

    /// Make a tiny executable implementing the adapter protocol under test.
    fn executable(path: &Path, script: &str) {
        write_test_executable(path, &format!("#!/bin/sh\n{script}\n"))
            .expect("write fixture executable");
    }

    /// Check translation of metadata and compilation arguments, and propagation of nonzero statuses.
    pub(super) fn proxy(code: u8) {
        use std::io;

        super::verus_cargo_proxy(iter::empty()).expect_err("a missing Cargo operation is rejected");
        let dir = tempfile::tempdir().expect("fixture directory");
        let program = dir.path().join("cargo");
        let arguments = dir.path().join("args");
        executable(
            &program,
            &format!("echo \"$@\" > \"$ARGS_FILE\"\nexit {code}"),
        );
        let unexpected = || {
            Err(super::ExecutionError::Io(io::Error::other(
                "unexpected flag",
            )))
        };
        let invoke = |operation: &str, kind: &str| {
            forward(
                Command::new(&program).env("ARGS_FILE", &arguments),
                OsString::from(operation),
                [OsString::from("--locked")].into_iter(),
                &program.clone().into_os_string(),
                |key| match key {
                    "RTI_VERUS_CARGO_PROXY" => Ok(kind.into()),
                    "RTI_VERUS_TARGET_NAME" => Ok("checker".into()),
                    "RTI_VERUS_WIDTH" => Ok("91".into()),
                    _ => unexpected(),
                },
                None,
            )
        };
        let read_args = || {
            fs::read_to_string(&arguments)
                .expect("read arguments")
                .trim_end()
                .to_owned()
        };
        for (operation, kind, expected) in [
            ("metadata", "lib", "metadata --locked"),
            (
                "build",
                "bin",
                "rustc --locked --bin checker -- --diagnostic-width 91",
            ),
            (
                "build",
                "lib",
                "rustc --locked --lib -- --diagnostic-width 91",
            ),
        ] {
            assert_eq!(
                invoke(operation, kind).expect("valid forwarding"),
                ExitCode::from(code)
            );
            assert_eq!(read_args(), expected);
        }
        for kind in ["cdylib", "dylib", "proc-macro", "rlib", "staticlib"] {
            assert_eq!(
                invoke("build", kind).expect("library target"),
                ExitCode::from(code)
            );
            assert_eq!(read_args(), "rustc --locked --lib -- --diagnostic-width 91");
        }
        assert_eq!(
            forward(
                Command::new(&program).env("ARGS_FILE", &arguments),
                OsString::from("build"),
                [OsString::from("--locked")].into_iter(),
                &program.clone().into_os_string(),
                |key| match key {
                    "RTI_VERUS_CARGO_PROXY" => Ok("lib".into()),
                    "RTI_VERUS_CAP_LINTS" => Ok("1".into()),
                    "RTI_VERUS_TARGET_NAME" => Ok("checker".into()),
                    "RTI_VERUS_WIDTH" => Ok("91".into()),
                    _ => unexpected(),
                },
                None,
            )
            .expect("mutant lint-cap forwarding"),
            ExitCode::from(code)
        );
        assert_eq!(
            read_args(),
            "rustc --locked --lib -- --diagnostic-width 91 --cap-lints allow"
        );
        assert!(matches!(
            invoke("bad", "lib").expect_err("unknown Cargo operation"),
            super::ExecutionError::UnexpectedCargoVerusOperation { operation }
                if operation == "bad"
        ));
        assert!(matches!(
            invoke("build", "integration-test").expect_err("unsupported Cargo target"),
            super::ExecutionError::UnsupportedVerusTarget { target }
                if target == "integration-test"
        ));
    }

    /// Bind proof evidence to the selected package and library target.
    fn proof_challenge() -> Challenge {
        use crate::mutation::{MutantId, MutationCampaign};
        use crate::workspace::{PackageName, SourcePath, TargetName};
        Challenge {
            candidate: Candidate {
                id: MutantId::try_new("one".to_owned()).expect("valid fixture mutant ID"),
                campaign: MutationCampaign::Exec,
                package: PackageName::try_new("fixture".to_owned()).expect("fixture package"),
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("fixture path"),
                function: None,
                start: 0,
                end: 1,
                original: "0".into(),
                replacement: "1".into(),
            },
            external_property_prefixes: Vec::new(),
            external_property_target: None,
            external_unit_prefixes: Vec::new(),
            external_unit_target: None,
            target_kind: super::TargetKind::Lib,
            target_name: TargetName::try_new("subject".to_owned()).expect("fixture target"),
            unit_prefixes: Vec::new(),
            property_prefixes: Vec::new(),
            verus_verified: true,
        }
    }

    /// Retain all verifier logs and receipts under one disposable run directory.
    fn proof_campaign(directory: &Path) -> Campaign {
        use crate::checkout::GitTreeId;
        Campaign {
            tree: GitTreeId::try_new("0".repeat(40)).expect("canonical fixture tree ID"),
            root: directory.into(),
            output: directory.into(),
            selected: Vec::new(),
        }
    }

    fn termination_status(failed: &str) {
        for message in [
            "error: assertion failed\nerror: could not compile `fixture` (lib) due to 1 previous error\nCargo was interrupted",
            "error: assertion failed\nerror: could not compile `fixture` (bin \"other\") due to 1 previous error",
            "error: assertion failed",
            "error: assertion failed\nerror: could not compile `fixture` (lib)\nerror: could not compile `fixture` (lib)",
        ] {
            assert!(!super::failed_obligation(
                failed,
                message,
                "could not compile `fixture` (lib)"
            ));
        }
        assert!(!super::failed_obligation(
            "  thread 'rustc' panicked at verifier.rs:1
verification results:: 0 verified, 1 errors",
            "error: assertion failed\nerror: could not compile `fixture` (lib)",
            "could not compile `fixture` (lib)",
        ));
        assert!(!super::failed_obligation(
            failed,
            "error: assertion failed\nerror: could not compile `fixture` (lib)\n\nCaused by:\n  process didn't exit successfully: `rustc` (signal: 15, SIGTERM: termination signal)",
            "could not compile `fixture` (lib)",
        ));
        assert!(super::failed_obligation(
            failed,
            "error: assertion failed\nerror: could not compile `fixture` (lib)\n\nCaused by:\n  process didn't exit successfully: `rustc` (exit status: 1)",
            "could not compile `fixture` (lib)",
        ));
        for note in [
            "thread 'rustc' completed",
            "note: previous input panicked at another location",
        ] {
            assert!(super::failed_obligation(
                failed,
                &format!(
                    "error: assertion failed\n{note}\nerror: could not compile `fixture` (lib)"
                ),
                "could not compile `fixture` (lib)",
            ));
        }
    }

    /// Reject interrupted Cargo output even when it contains a proof diagnostic.
    fn interrupted_proof(failed: &str, campaign: &Campaign, item: &Challenge, program: &Path) {
        const INTERRUPTED: i32 = 2;
        termination_status(failed);
        for interruption in ["", "Cargo was interrupted"] {
            executable(
                program,
                &format!(
                    "printf '%s\\n' '{failed}'\nprintf '%s\\n' 'error: assertion failed' 'error: could not compile `fixture` (lib) due to 1 previous error' '{interruption}' >&2\nexit {INTERRUPTED}"
                ),
            );
            let error = target(campaign, item, true, program, &mut Vec::new())
                .expect_err("an interruption is not a proof kill");
            assert!(matches!(
                error,
                super::ExecutionError::UnattributedVerusFailure { key } if key == "one"
            ));
            assert!(!campaign.output.join("one.json").exists());
        }
    }

    /// Verify that a physical Verus `E0308` type rejection writes a structure receipt and succeeds.
    fn structure_rejection(dir: &Path, campaign: &Campaign, item: &Challenge, program: &Path) {
        use serde_json::json;
        use std::env;
        fs::create_dir_all(dir.join("src")).expect("fixture src");
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nname = \"subject\"\npath = \"src/lib.rs\"\n",
        )
        .expect("fixture manifest");
        fs::write(
            dir.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("fixture lock");
        fs::write(dir.join("src/lib.rs"), "pub fn f() -> u8 { 1 }\n").expect("fixture source");
        let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
        let pkg_id = package_id(dir, Path::new(&cargo), "fixture").expect("fixture package id");
        for code in super::super::compiler::TYPE_REJECTION_CODES {
            let record = json!({
                "reason": "compiler-message",
                "package_id": pkg_id,
                "manifest_path": dir.join("Cargo.toml"),
                "target": {"name": item.target_name, "kind": [item.target_kind]},
                "message": {
                    "level": "error",
                    "message": "mismatched types",
                    "code": {"code": code},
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
            executable(
                program,
                &format!(
                    "case \"$*\" in *--all-features*) ;; *) exit 18 ;; esac\nif [ \"${{RTI_VERUS_PHYSICAL_DIAGNOSTICS:-}}\" = 1 ]; then\n  [ \"${{RTI_VERUS_CAP_LINTS:-}}\" = 1 ] || exit 19\n  printf '%s\\n' '{json_line}'\n  exit 101\nfi\nprintf 'error[{code}]: mismatched types\\n' >&2\nexit 101"
                ),
            );
            let outcome = target(campaign, item, true, program, &mut Vec::new())
                .expect("attributed structural error is a structural kill");
            assert_eq!(outcome, TargetOutcome::StructureRejected);
            let receipt_path = dir.join("one.json");
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&receipt_path).expect("structure receipt"))
                    .expect("valid structure json");
            assert_eq!(
                saved.get("evidence").and_then(serde_json::Value::as_str),
                Some("structure")
            );
            fs::remove_file(&receipt_path).expect("clear structure receipt");
            let _baseline = target(campaign, item, false, program, &mut Vec::new())
                .expect_err("baseline structural error must fail");
            assert!(!receipt_path.exists());
            executable(
                program,
                &format!(
                    "if [ \"$RTI_VERUS_PHYSICAL_DIAGNOSTICS\" = 1 ]; then\n  printf '%s\\n' '{json_line}'\n  exit 0\nfi\nprintf 'error[{code}]: mismatched types\\n' >&2\nexit 101"
                ),
            );
            let _unexpected_exit = target(campaign, item, true, program, &mut Vec::new())
                .expect_err("non-101 physical diagnostic rerun must not claim structure kill");
            assert!(!receipt_path.exists());
        }
    }

    /// Append the fixture compilation target line when a diagnostic omits one.
    fn with_target(message: &str) -> String {
        if !message.is_empty() && !message.contains("error: could not compile `") {
            format!("{message}\nerror: could not compile `fixture` (lib)")
        } else {
            message.to_owned()
        }
    }

    /// Exercise clean, stale, failed, and unlocated proof responses.
    pub(super) fn proof(count: u16) {
        const OK: i32 = 0;
        const FAILED: i32 = super::CARGO_BUILD_FAILED;
        let dir = tempfile::tempdir().expect("fixture directory");
        let program = dir.path().join("verifier");
        let campaign = proof_campaign(dir.path());
        let item = proof_challenge();
        let positive_summary = format!("verification results:: {count} verified, 0 errors");
        let failed = "verification results:: 0 verified, 1 errors";
        structure_rejection(dir.path(), &campaign, &item, &program);
        interrupted_proof(failed, &campaign, &item, &program);
        let type_invariant =
            "error: constructed value may fail to meet its declared type invariant";
        let missing_summary = |message| ("", message, FAILED, false, false);
        let obligation = |message| (failed, message, FAILED, false, true);
        let inconclusive = |message| (failed, message, FAILED, false, false);
        let unverified = |summary| (summary, "", OK, false, false);
        for (summary, message, code, success, proof) in [
            (positive_summary.as_str(), "", OK, true, false),
            unverified("verification results:: 0 verified, 0 errors"),
            unverified(
                "verification results:: 1 verified, 0 errors\nverification results:: 0 verified, 0 errors",
            ),
            unverified(
                "verification results:: 1 verified, 0 errors\nverification results:: malformed",
            ),
            (
                "verification results:: 0 verified, 0 errors\nverification results:: 1 verified, 0 errors",
                "",
                OK,
                true,
                false,
            ),
            (
                "verification results:: 0 verified, 1 errors\nverification results:: 1 verified, 0 errors",
                "error: assertion failed",
                FAILED,
                false,
                false,
            ),
            unverified("verification results:: 1 verified, 1 errors"),
            obligation("error: postcondition not satisfied"),
            obligation("error: assertion failed"),
            obligation(type_invariant),
            missing_summary(type_invariant),
            inconclusive(
                "error: constructed value may fail to meet its declared type invariant for an unknown reason",
            ),
            obligation(
                "error: assertion failed\nerror: could not compile `fixture` (lib) due to 1 previous error",
            ),
            obligation("error: assertion failed\nerror: aborting due to 1 previous error"),
            missing_summary("error: assertion backend unavailable"),
            missing_summary("error: postcondition not satisfied"),
            inconclusive("error: assertion backend unavailable"),
            inconclusive("error: assertion failed\nerror: resource limit exceeded"),
            inconclusive("error: assertion failed\nerror[E0308]: mismatched types"),
            inconclusive("error: assertion failed\nfatal runtime error: stack overflow"),
            inconclusive(
                "error: postcondition not satisfied\nerror: could not compile `dependency` (lib) due to 1 previous error",
            ),
            missing_summary("verifier crashed"),
        ] {
            let diagnostic = with_target(message);
            for mutant in [false, true] {
                executable(
                    &program,
                    &format!(
                        "test \"$CARGO_TERM_COLOR\" = never || {{ printf '\\033[31merror\\033[0m\\n' >&2; exit 1; }}\ntest -d \"$RTI_VERUS_REFRESH\" || exit 120\nprintf %s \"$RTI_VERUS_REFRESH\" > marker\nprintf '%s\\n' '{summary}'\nprintf '%s\\n' '{diagnostic}' >&2\nexit {code}"
                    ),
                );
                let mut output = Vec::new();
                assert_eq!(
                    target(&campaign, &item, mutant, &program, &mut output).ok(),
                    success.then_some(TargetOutcome::RunTests)
                );
                let marker =
                    fs::read_to_string(dir.path().join("marker")).expect("active verifier marker");
                assert!(!Path::new(&marker).exists());
                let receipt = dir.path().join("one.json");
                assert_eq!(receipt.exists(), mutant && proof);
                if receipt.exists() {
                    fs::remove_file(receipt).expect("clear previous fixture receipt");
                }
                let log = dir.path().join(if mutant {
                    "one.verus.log"
                } else {
                    "baseline.fixture.lib.subject.verus.log"
                });
                assert_eq!(
                    fs::read_to_string(log)
                        .expect("retained verifier log")
                        .trim_end(),
                    format!("{summary}\n\n{diagnostic}").trim_end()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! Deterministic verifier adapter witnesses.
    mod verus_cargo_proxy {
        //! Preserve the complete subprocess result.
        #[test]
        fn forwards_metadata_and_root_build() {
            super::super::test_support::proxy(7);
        }
    }

    mod target {
        //! Minimum positive proof and source-attributed rejection.
        #[test]
        fn summary_and_failure() {
            super::super::test_support::proof(1);
        }
    }
}

#[cfg(test)]
mod proptests {
    #![expect(
        clippy::unseparated_literal_suffix,
        reason = "the generated ranges specify input widths"
    )]
    //! Parameterized subprocess and verifier properties.
    mod verus_cargo_proxy {
        //! Preserve all portable subprocess exit codes.
        proptest::proptest! {
            #![proptest_config(super::super::super::test_support::cases(4))]
            #[test] fn preserves_status(code in 0u8..126){super::super::test_support::proxy(code);}
        }
    }

    mod target {
        //! Any strictly positive verified count permits a clean oracle result.
        proptest::proptest! {
            #![proptest_config(super::super::super::test_support::cases(4))]
            #[test] fn checks_reported_count(count in 1u16..=u16::MAX){super::super::test_support::proof(count);}
        }
    }
}
