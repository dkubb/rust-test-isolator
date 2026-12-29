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
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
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

/// Environment inputs for proxying `cargo-verus` inner Cargo and `RUSTC_WRAPPER` calls.
struct ProxyContext<'ctx> {
    /// Original `RUSTC_WRAPPER` saved before chaining this executable as wrapper.
    original_rustc_wrapper: Option<OsString>,
    /// Whether Cargo is compiling the primary workspace package rather than a dependency.
    primary_package: bool,
    /// Real `cargo` executable path to invoke for `check` and `metadata`.
    real: &'ctx OsStr,
    /// Active `RUSTC_WRAPPER` passed by `cargo-verus` before wrapping.
    rustc_wrapper: Option<OsString>,
    /// Current `rti` executable path used when chaining `RUSTC_WRAPPER`.
    wrapper: &'ctx Path,
}

/// Parameters for constructing one proxied `cargo-verus verus verify` or `focus` invocation.
struct CommandSpec<'spec> {
    /// Campaign context owning the checkout root and output directory.
    campaign: &'spec Campaign,
    /// Real `cargo` executable path forwarded via `RTI_ORIGINAL_CARGO`.
    cargo: &'spec OsStr,
    /// Selected challenge identifying package, target kind, and target name.
    item: &'spec Challenge,
    /// Whether to request JSON diagnostics with physical source paths.
    json_diagnostics: bool,
    /// Per-attempt scratch directory passed to `--log-dir` to refresh root verification.
    marker: &'spec Path,
    /// Whether this invocation checks a mutated source rather than the baseline.
    mutant: bool,
    /// Path to the `cargo-verus` executable.
    verifier: &'spec Path,
    /// Optional sibling `z3` executable path to pin via `VERUS_Z3_PATH` when unset.
    z3_path: Option<&'spec Path>,
}

/// Check whether a filesystem path is a regular executable file on Unix.
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Resolve an executable sibling `z3` next to the resolved `cargo-verus` binary when
/// `VERUS_Z3_PATH` is unset or empty, following symlinks on the verifier binary.
fn resolve_sibling_z3(
    verifier: &Path,
    existing_z3: Option<&OsStr>,
    search_path: Option<&OsStr>,
) -> Option<PathBuf> {
    if existing_z3.is_some_and(|value| !value.is_empty()) {
        return None;
    }
    let located = if verifier
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        verifier.to_path_buf()
    } else {
        env::split_paths(search_path?)
            .map(|dir| dir.join(verifier))
            .find(|candidate| is_executable_file(candidate))?
    };
    let canonical = fs::canonicalize(&located).unwrap_or(located);
    let sibling = canonical.parent()?.join("z3");
    is_executable_file(&sibling).then_some(sibling)
}

/// Resolve the Cargo executable name, defaulting to `cargo` when `CARGO` is unset.
fn cargo_program(configured: Option<OsString>) -> OsString {
    configured.unwrap_or_else(|| OsString::from("cargo"))
}

/// Cargo-verus uses `CARGO` for metadata and check-only compilation. Only the selected root
/// receives diagnostic flags via chained `RUSTC_WRAPPER`; dependencies keep their fingerprints.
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
    let real = cargo_program(env::var_os("RTI_ORIGINAL_CARGO"));
    let wrapper = env::current_exe()?;
    let context = ProxyContext {
        original_rustc_wrapper: env::var_os("RTI_ORIGINAL_RUSTC_WRAPPER"),
        primary_package: env::var_os("CARGO_PRIMARY_PACKAGE").is_some(),
        real: &real,
        rustc_wrapper: env::var_os("RUSTC_WRAPPER"),
        wrapper: &wrapper,
    };
    let flags = |name: &str| env::var(name).map_err(ExecutionError::from);
    forward(operation, args, &context, flags, &[])
}

/// Forward Cargo (`check`/`metadata`) or chained `RUSTC_WRAPPER` invocations with root-only flags.
fn forward(
    operation: OsString,
    args: impl Iterator<Item = OsString>,
    context: &ProxyContext<'_>,
    flag: impl Fn(&str) -> Result<String, ExecutionError>,
    extra_env: &[(&str, &OsStr)],
) -> Result<ExitCode, ExecutionError> {
    if let Some(original) = context.original_rustc_wrapper.as_deref() {
        let mut command = Command::new(original);
        command
            .envs(extra_env.iter().copied())
            .env_remove("RTI_VERUS_CARGO_PROXY")
            .env_remove("RTI_ORIGINAL_RUSTC_WRAPPER")
            .env_remove("RTI_VERUS_CAP_LINTS")
            .env_remove("RTI_VERUS_PHYSICAL_DIAGNOSTICS")
            .env_remove("RTI_VERUS_WIDTH")
            .env("RUSTC_WRAPPER", original)
            .arg(operation)
            .args(args);
        if context.primary_package {
            command
                .arg("--diagnostic-width")
                .arg(flag("RTI_VERUS_WIDTH")?);
            if matches!(flag("RTI_VERUS_CAP_LINTS").as_deref(), Ok("1")) {
                command.args(["--cap-lints", "allow"]);
            }
            if matches!(flag("RTI_VERUS_PHYSICAL_DIAGNOSTICS").as_deref(), Ok("1")) {
                command.arg("--remap-path-scope=macro,coverage,debuginfo,object");
            }
        }
        let status = command.status()?;
        return Ok(ExitCode::from(u8::try_from(
            status.code().ok_or(ExecutionError::CargoInterrupted)?,
        )?));
    }
    let mut command = Command::new(context.real);
    command
        .envs(extra_env.iter().copied())
        .env_remove("RTI_VERUS_TARGET_NAME")
        .env_remove("RTI_ORIGINAL_CARGO")
        .env("CARGO", context.real);
    match operation.to_str() {
        Some("check") => {
            command.arg("check").args(args);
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
            let original = context
                .rustc_wrapper
                .as_deref()
                .ok_or(ExecutionError::Var(env::VarError::NotPresent))?;
            // Keep RTI_VERUS_CARGO_PROXY set so main routes the chained RUSTC_WRAPPER back here.
            command
                .env("RTI_ORIGINAL_RUSTC_WRAPPER", original)
                .env("RUSTC_WRAPPER", context.wrapper);
        }
        Some("metadata") => {
            command
                .env_remove("RTI_VERUS_CARGO_PROXY")
                .env_remove("RTI_VERUS_CAP_LINTS")
                .env_remove("RTI_VERUS_PHYSICAL_DIAGNOSTICS")
                .env_remove("RTI_VERUS_WIDTH")
                .env_remove("RTI_ORIGINAL_RUSTC_WRAPPER")
                .arg(operation)
                .args(args);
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

/// Prepare the proxied `cargo verus verify` (baseline, verifying dependencies) or
/// `cargo verus focus` (mutant, crate-only) command for one check-only target verification.
fn verus_command(spec: &CommandSpec<'_>) -> Result<Command, ExecutionError> {
    let subcommand = if spec.mutant { "focus" } else { "verify" };
    let mut command = Command::new(spec.verifier);
    command.current_dir(&spec.campaign.root).args([
        "verus",
        subcommand,
        "--locked",
        "--all-features",
        "-p",
        spec.item.candidate.package.as_inner(),
        "--fwd-verus-args-to",
        "roots",
    ]);
    if spec.json_diagnostics {
        command.arg("--message-format=json");
    }
    command
        .args(["--", "--multiple-errors", "0", "--log-dir"])
        .arg(spec.marker)
        .env("CARGO", env::current_exe()?)
        .env("RTI_ORIGINAL_CARGO", spec.cargo)
        .env_remove("RTI_ORIGINAL_RUSTC_WRAPPER")
        .env_remove("RTI_VERUS_PHYSICAL_DIAGNOSTICS")
        .env("RTI_VERUS_CARGO_PROXY", spec.item.target_kind.as_str())
        .env("RTI_VERUS_TARGET_NAME", spec.item.target_name.as_inner())
        .env("CARGO_TERM_COLOR", "never")
        .env("RTI_VERUS_WIDTH", "90")
        .envs(spec.z3_path.map(|path| ("VERUS_Z3_PATH", path.as_os_str())));
    if spec.mutant {
        command.env("RTI_VERUS_CAP_LINTS", "1");
    } else {
        command.env_remove("RTI_VERUS_CAP_LINTS");
    }
    if spec.json_diagnostics {
        command.env("RTI_VERUS_PHYSICAL_DIAGNOSTICS", "1");
    }
    Ok(command)
}

/// Rerun a type-failing mutant with physical diagnostic paths to confirm a structural kill.
fn check_structure_rejection(
    spec: &CommandSpec<'_>,
) -> Result<Option<serde_json::Value>, ExecutionError> {
    let physical_marker = spec.marker.join("physical");
    let physical_spec = CommandSpec {
        json_diagnostics: true,
        marker: &physical_marker,
        ..*spec
    };
    let physical = verus_command(&physical_spec)?.output()?;
    let diagnostics = String::from_utf8(physical.stdout)?;
    let records = diagnostics
        .lines()
        .filter(|line| !line.starts_with("verification results:: "))
        .map(serde_json::from_str)
        .collect::<ParseResult<Vec<_>, _>>()?;
    if physical.status.code() != Some(CARGO_BUILD_FAILED) {
        return Ok(None);
    }
    type_rejection(&spec.campaign.root, spec.item, &records, || {
        package_id(
            &spec.campaign.root,
            Path::new(spec.cargo),
            spec.item.candidate.package.as_inner(),
        )
    })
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
    let cargo = cargo_program(env::var_os("CARGO"));
    // Warm Cargo skips verifier output. Pass a per-attempt `--log-dir` to the root crate via
    // `cargo-verus verify`/`focus --fwd-verus-args-to roots`, preserving dependency fingerprints.
    let marker = tempfile::Builder::new()
        .prefix("verify-")
        .tempdir_in(&campaign.output)?;
    let z3_path = resolve_sibling_z3(
        verifier,
        env::var_os("VERUS_Z3_PATH").as_deref(),
        env::var_os("PATH").as_deref(),
    );
    let spec = CommandSpec {
        campaign,
        cargo: &cargo,
        item,
        json_diagnostics: false,
        marker: marker.path(),
        mutant,
        verifier,
        z3_path: z3_path.as_deref(),
    };
    let mut command = verus_command(&spec)?;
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
                if has_type_rejection_line(&stderr)
                    && let Some(reason) = check_structure_rejection(&spec)?
                {
                    receipt(campaign, item, CheckEvidence::Structure, reason)?;
                    return Ok(TargetOutcome::StructureRejected);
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
        Campaign, Challenge, CommandSpec, ExitCode, OsStr, OsString, Path, ProxyContext,
        TargetOutcome, cargo_program, forward, package_id, resolve_sibling_z3, target,
        verus_command,
    };
    use crate::execution::Candidate;
    use crate::test_support::write_test_executable;
    use core::iter;
    use std::fs;

    /// Make a tiny executable implementing the adapter protocol under test.
    fn executable(path: &Path, script: &str) {
        write_test_executable(path, &format!("#!/bin/sh\n{script}\n"))
            .expect("write fixture executable");
    }

    /// Exercise chained `RUSTC_WRAPPER` forwarding for dependencies, primary roots, and missing wrapper errors.
    fn proxy_wrapper_checks(
        code: u8,
        program: &Path,
        wrapper: &Path,
        orig_wrapper: &Path,
        extra_env: &[(&str, &OsStr)],
        read_args: &impl Fn() -> String,
        read_env: &impl Fn() -> String,
    ) {
        use std::io;
        let unexpected = || {
            Err(super::ExecutionError::Io(io::Error::other(
                "unexpected flag",
            )))
        };
        let dep_ctx = ProxyContext {
            original_rustc_wrapper: Some(orig_wrapper.to_path_buf().into_os_string()),
            primary_package: false,
            real: program.as_os_str(),
            rustc_wrapper: Some(wrapper.to_path_buf().into_os_string()),
            wrapper,
        };
        assert_eq!(
            forward(
                OsString::from("rustc"),
                [OsString::from("--crate-name"), OsString::from("dep")].into_iter(),
                &dep_ctx,
                |_| unexpected(),
                extra_env,
            )
            .expect("dependency wrapper forwarding"),
            ExitCode::from(code)
        );
        assert_eq!(read_args(), "rustc --crate-name dep");
        assert!(read_env().contains(&format!("proxy=|orig=|wrap={}|", orig_wrapper.display())));

        let primary_ctx = ProxyContext {
            original_rustc_wrapper: Some(orig_wrapper.to_path_buf().into_os_string()),
            primary_package: true,
            real: program.as_os_str(),
            rustc_wrapper: Some(wrapper.to_path_buf().into_os_string()),
            wrapper,
        };
        assert_eq!(
            forward(
                OsString::from("rustc"),
                [OsString::from("--crate-name"), OsString::from("root")].into_iter(),
                &primary_ctx,
                |key| match key {
                    "RTI_VERUS_WIDTH" => Ok("91".into()),
                    "RTI_VERUS_CAP_LINTS" | "RTI_VERUS_PHYSICAL_DIAGNOSTICS" => Ok("1".into()),
                    _ => unexpected(),
                },
                extra_env,
            )
            .expect("primary wrapper forwarding"),
            ExitCode::from(code)
        );
        assert_eq!(
            read_args(),
            "rustc --crate-name root --diagnostic-width 91 --cap-lints allow --remap-path-scope=macro,coverage,debuginfo,object"
        );
        assert!(read_env().contains(&format!("proxy=|orig=|wrap={}|", orig_wrapper.display())));

        assert_eq!(
            forward(
                OsString::from("rustc"),
                [OsString::from("--crate-name"), OsString::from("root")].into_iter(),
                &primary_ctx,
                |key| match key {
                    "RTI_VERUS_WIDTH" => Ok("91".into()),
                    _ => unexpected(),
                },
                extra_env,
            )
            .expect("primary baseline wrapper forwarding"),
            ExitCode::from(code)
        );
        assert_eq!(read_args(), "rustc --crate-name root --diagnostic-width 91");

        assert_eq!(cargo_program(None), OsString::from("cargo"));
        assert_eq!(
            cargo_program(Some(OsString::from("/custom/cargo"))),
            OsString::from("/custom/cargo")
        );
        let _missing = super::verus_cargo_proxy(iter::empty())
            .expect_err("a missing Cargo operation is rejected");
        let _bad_op = super::verus_cargo_proxy([OsString::from("bad")].into_iter())
            .expect_err("unknown Cargo operation is rejected");
        let missing_wrap_ctx = ProxyContext {
            original_rustc_wrapper: None,
            primary_package: false,
            real: program.as_os_str(),
            rustc_wrapper: None,
            wrapper,
        };
        let _missing_wrap = forward(
            OsString::from("check"),
            iter::empty(),
            &missing_wrap_ctx,
            |key| match key {
                "RTI_VERUS_CARGO_PROXY" => Ok("lib".into()),
                _ => unexpected(),
            },
            extra_env,
        )
        .expect_err("missing RUSTC_WRAPPER must fail");
    }

    /// Check `check`/`metadata` forwarding, chained `RUSTC_WRAPPER` flags, and status propagation.
    pub(super) fn proxy(code: u8) {
        use std::io;

        let dir = tempfile::tempdir().expect("fixture directory");
        let program = dir.path().join("cargo");
        let wrapper = dir.path().join("rti-wrapper");
        let orig_wrapper = dir.path().join("verus-wrapper");
        let arguments = dir.path().join("args");
        let env_dump = dir.path().join("env");
        let script = format!(
            "printf '%s\\n' \"$*\" > \"$ARGS_FILE\"\nprintf 'proxy=%s|orig=%s|wrap=%s|cap=%s|phys=%s|width=%s|target=%s|cargo=%s\\n' \"${{RTI_VERUS_CARGO_PROXY:-}}\" \"${{RTI_ORIGINAL_RUSTC_WRAPPER:-}}\" \"${{RUSTC_WRAPPER:-}}\" \"${{RTI_VERUS_CAP_LINTS:-}}\" \"${{RTI_VERUS_PHYSICAL_DIAGNOSTICS:-}}\" \"${{RTI_VERUS_WIDTH:-}}\" \"${{RTI_VERUS_TARGET_NAME:-}}\" \"${{CARGO:-}}\" > \"$ENV_FILE\"\nexit {code}"
        );
        executable(&program, &script);
        executable(&orig_wrapper, &script);
        let unexpected = || {
            Err(super::ExecutionError::Io(io::Error::other(
                "unexpected flag",
            )))
        };
        let extra_env = [
            ("ARGS_FILE", arguments.as_os_str()),
            ("ENV_FILE", env_dump.as_os_str()),
        ];
        let read_args = || {
            fs::read_to_string(&arguments)
                .expect("read arguments")
                .trim_end()
                .to_owned()
        };
        let read_env = || {
            fs::read_to_string(&env_dump)
                .expect("read env")
                .trim_end()
                .to_owned()
        };
        let invoke = |operation: &str, kind: &str| {
            let ctx = ProxyContext {
                original_rustc_wrapper: None,
                primary_package: false,
                real: program.as_os_str(),
                rustc_wrapper: Some(orig_wrapper.clone().into_os_string()),
                wrapper: &wrapper,
            };
            forward(
                OsString::from(operation),
                [OsString::from("--locked")].into_iter(),
                &ctx,
                |key| match key {
                    "RTI_VERUS_CARGO_PROXY" => Ok(kind.into()),
                    "RTI_VERUS_TARGET_NAME" => Ok("checker".into()),
                    _ => unexpected(),
                },
                &extra_env,
            )
        };
        for (operation, kind, expected) in [
            ("metadata", "lib", "metadata --locked"),
            ("check", "bin", "check --locked --bin checker"),
            ("check", "lib", "check --locked --lib"),
        ] {
            assert_eq!(
                invoke(operation, kind).expect("valid forwarding"),
                ExitCode::from(code)
            );
            assert_eq!(read_args(), expected);
            if operation == "check" {
                assert!(read_env().contains(&format!(
                    "orig={}|wrap={}|",
                    orig_wrapper.display(),
                    wrapper.display()
                )));
            } else {
                assert!(read_env().starts_with("proxy=|orig=|"));
            }
        }
        for kind in ["cdylib", "dylib", "proc-macro", "rlib", "staticlib"] {
            assert_eq!(
                invoke("check", kind).expect("library target"),
                ExitCode::from(code)
            );
            assert_eq!(read_args(), "check --locked --lib");
        }
        proxy_wrapper_checks(
            code,
            &program,
            &wrapper,
            &orig_wrapper,
            &extra_env,
            &read_args,
            &read_env,
        );

        assert!(matches!(
            invoke("build", "lib").expect_err("unknown Cargo operation"),
            super::ExecutionError::UnexpectedCargoVerusOperation { operation }
                if operation == "build"
        ));
        assert!(matches!(
            invoke("check", "integration-test").expect_err("unsupported Cargo target"),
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

    /// Verify that a physical Verus type rejection writes a structure receipt and succeeds.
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
        let cargo = cargo_program(env::var_os("CARGO"));
        let pkg_id = package_id(dir, Path::new(&cargo), "fixture").expect("fixture package id");
        let code = "E0308";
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
                "if [ \"${{RTI_VERUS_CAP_LINTS:-}}\" = 1 ]; then\n  case \"$*\" in *'verus focus'*--all-features*'--fwd-verus-args-to roots'*'--multiple-errors 0'*) ;; *) exit 18 ;; esac\nelse\n  case \"$*\" in *'verus verify'*--all-features*'--fwd-verus-args-to roots'*'--multiple-errors 0'*) ;; *) exit 18 ;; esac\nfi\nif [ \"${{RTI_VERUS_PHYSICAL_DIAGNOSTICS:-}}\" = 1 ]; then\n  [ \"${{RTI_VERUS_CAP_LINTS:-}}\" = 1 ] || exit 19\n  case \"$*\" in *--message-format=json*) ;; *) exit 20 ;; esac\n  case \"$*\" in *--log-dir*/physical*) ;; *) exit 21 ;; esac\n  printf '%s\\n' '{json_line}'\n  exit 101\nfi\nprintf 'error[{code}]: mismatched types\\n' >&2\nexit 101"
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

    /// Append the fixture compilation target line when a diagnostic omits one.
    fn with_target(message: &str) -> String {
        if !message.is_empty() && !message.contains("error: could not compile `") {
            format!("{message}\nerror: could not compile `fixture` (lib)")
        } else {
            message.to_owned()
        }
    }

    /// Verify baseline runs `cargo verus verify` (with deps) while mutants run `cargo verus focus`.
    pub(super) fn baseline_and_mutant_subcommands() {
        let dir = tempfile::tempdir().expect("subcommand fixture dir");
        let campaign = proof_campaign(dir.path());
        let item = proof_challenge();
        let verifier = dir.path().join("cargo-verus");
        let baseline = verus_command(&CommandSpec {
            campaign: &campaign,
            cargo: OsStr::new("cargo"),
            item: &item,
            json_diagnostics: false,
            marker: dir.path(),
            mutant: false,
            verifier: &verifier,
            z3_path: None,
        })
        .expect("baseline command");
        let baseline_args: Vec<&OsStr> = baseline.get_args().collect();
        assert_eq!(
            baseline_args.get(..2),
            Some([OsStr::new("verus"), OsStr::new("verify")].as_slice())
        );
        let mutant = verus_command(&CommandSpec {
            campaign: &campaign,
            cargo: OsStr::new("cargo"),
            item: &item,
            json_diagnostics: false,
            marker: dir.path(),
            mutant: true,
            verifier: &verifier,
            z3_path: None,
        })
        .expect("mutant command");
        let mutant_args: Vec<&OsStr> = mutant.get_args().collect();
        assert_eq!(
            mutant_args.get(..2),
            Some([OsStr::new("verus"), OsStr::new("focus")].as_slice())
        );
    }

    /// Verify executable sibling Z3 resolution across direct paths, symlinks, `PATH`, and overrides.
    pub(super) fn sibling_z3(tool_name: &str) {
        use std::env;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = tempfile::tempdir().expect("z3 fixture directory");
        let campaign = proof_campaign(dir.path());
        let item = proof_challenge();
        let real_dir = dir.path().join("real-verus");
        let link_dir = dir.path().join("bin");
        let no_z3_dir = dir.path().join("no-z3");
        fs::create_dir_all(&real_dir).expect("real verus dir");
        fs::create_dir_all(&link_dir).expect("link dir");
        fs::create_dir_all(&no_z3_dir).expect("no-z3 dir");

        let real_tool = real_dir.join(tool_name);
        let z3 = real_dir.join("z3");
        executable(&real_tool, "exit 0");
        fs::write(&z3, "#!/bin/sh\nexit 0\n").expect("write non-executable z3");
        fs::set_permissions(&z3, fs::Permissions::from_mode(0o644)).expect("clear exec bit");

        // Non-executable z3 must not be selected.
        assert_eq!(resolve_sibling_z3(&real_tool, None, None), None);

        // Make z3 executable; direct path and empty VERUS_Z3_PATH both resolve it.
        executable(&z3, "exit 0");
        let canonical_z3 = fs::canonicalize(&z3).expect("canonical z3");
        assert_eq!(
            resolve_sibling_z3(&real_tool, None, None),
            Some(canonical_z3.clone())
        );
        assert_eq!(
            resolve_sibling_z3(&real_tool, Some(OsStr::new("")), None),
            Some(canonical_z3.clone())
        );
        // Non-empty VERUS_Z3_PATH is preserved (returns None).
        assert_eq!(
            resolve_sibling_z3(&real_tool, Some(OsStr::new("/explicit/z3")), None),
            None
        );

        // Symlinked cargo-verus resolves through canonicalize to the real sibling z3.
        let link_tool = link_dir.join(tool_name);
        symlink(&real_tool, &link_tool).expect("symlink verifier");
        assert_eq!(
            resolve_sibling_z3(&link_tool, None, None),
            Some(canonical_z3.clone())
        );

        // PATH lookup skips directories without an executable tool and follows symlinks.
        let missing_dir = dir.path().join("missing");
        let non_exec_dir = dir.path().join("non-exec");
        fs::create_dir_all(&non_exec_dir).expect("non-exec dir");
        let non_exec_tool = non_exec_dir.join(tool_name);
        fs::write(&non_exec_tool, "#!/bin/sh\n").expect("write non-exec tool");
        fs::set_permissions(&non_exec_tool, fs::Permissions::from_mode(0o644))
            .expect("clear tool exec bit");
        let search =
            env::join_paths([&missing_dir, &non_exec_dir, &link_dir]).expect("join search path");
        assert_eq!(
            resolve_sibling_z3(Path::new(tool_name), None, Some(search.as_os_str())),
            Some(canonical_z3.clone())
        );
        assert_eq!(resolve_sibling_z3(Path::new(tool_name), None, None), None);

        // Directory without sibling z3 returns None.
        let lone_tool = no_z3_dir.join(tool_name);
        executable(&lone_tool, "exit 0");
        assert_eq!(resolve_sibling_z3(&lone_tool, None, None), None);

        // verus_command pins VERUS_Z3_PATH when z3_path is Some and omits it when None.
        let with_z3 = verus_command(&CommandSpec {
            campaign: &campaign,
            cargo: OsStr::new("cargo"),
            item: &item,
            json_diagnostics: false,
            marker: dir.path(),
            mutant: false,
            verifier: &real_tool,
            z3_path: Some(&canonical_z3),
        })
        .expect("build command with sibling z3");
        assert!(with_z3.get_envs().any(|(key, val)| {
            key == OsStr::new("VERUS_Z3_PATH") && val == Some(canonical_z3.as_os_str())
        }));
        let without_z3 = verus_command(&CommandSpec {
            campaign: &campaign,
            cargo: OsStr::new("cargo"),
            item: &item,
            json_diagnostics: false,
            marker: dir.path(),
            mutant: false,
            verifier: &lone_tool,
            z3_path: None,
        })
        .expect("build command without sibling z3");
        assert!(
            !without_z3
                .get_envs()
                .any(|(key, _)| key == OsStr::new("VERUS_Z3_PATH"))
        );
    }

    /// Exercise clean, partial-rejected, stale, failed, and unlocated proof responses.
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
                        "test \"$CARGO_TERM_COLOR\" = never || {{ printf '\\033[31merror\\033[0m\\n' >&2; exit 1; }}\ncase \"$*\" in *'-- --multiple-errors 0 --log-dir '*) ;; *) exit 119 ;; esac\nmarker=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--log-dir' ]; then marker=\"$arg\"; fi\n  prev=\"$arg\"\ndone\ntest -d \"$marker\" || exit 120\nprintf %s \"$marker\" > marker\nprintf '%s\\n' '{summary}'\nprintf '%s\\n' '{diagnostic}' >&2\nexit {code}"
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
        fn forwards_metadata_and_root_check() {
            super::super::test_support::proxy(7);
        }
    }

    mod target {
        //! Minimum positive proof and source-attributed rejection.
        #[test]
        fn summary_and_failure() {
            super::super::test_support::proof(1);
        }

        #[test]
        fn selects_verify_for_baseline_and_focus_for_mutants() {
            super::super::test_support::baseline_and_mutant_subcommands();
        }

        #[test]
        fn resolves_executable_sibling_z3() {
            super::super::test_support::sibling_z3("cargo-verus");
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
            #[test] fn resolves_generated_sibling_z3(name in "verus_[a-z0-9_-]{1,8}"){super::super::test_support::sibling_z3(&name);}
        }
    }
}
