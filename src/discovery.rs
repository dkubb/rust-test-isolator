//! Discover candidate substitutions using the same runner configuration as execution.

#![expect(
    clippy::question_mark_used,
    reason = "propagate failed process, file and evidence operations to the run boundary"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "keep each stage of the protocol and its records together"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "these operating-system adapters use the standard library"
)]
#![cfg_attr(
    test,
    expect(
        clippy::self_named_module_files,
        reason = "the inventory fixtures share their source module name"
    )
)]

#[cfg(test)]
pub(crate) mod test_support;
use crate::checkout::{Checkout, CheckoutError, Edit, GitTreeId};
use crate::mutation::{Candidate, CandidateError, MutantId, RawCandidate};
use core::fmt;
use core::num::NonZeroUsize;
use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf, absolute};
use std::process::{Command, Output};
use toml::{de::Error as TomlDeError, ser::Error as TomlSerError};

/// Unsupported `.verus-mutants.toml` custom oracle configuration key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CustomCampaignKey {
    /// Custom `manual_mutant` campaign table.
    ManualMutant,
    /// Custom `operator_oracles` campaign table.
    OperatorOracles,
}

impl CustomCampaignKey {
    /// Wire key name inside `.verus-mutants.toml`.
    const fn as_str(self) -> &'static str {
        match self {
            Self::ManualMutant => "manual_mutant",
            Self::OperatorOracles => "operator_oracles",
        }
    }
}

impl fmt::Display for CustomCampaignKey {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Failure validating the mutation runner, writing its configuration, or listing candidate mutations.
#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::module_name_repetitions,
    reason = "DiscoveryError is the public module error type"
)]
pub enum DiscoveryError {
    /// Discovered candidate failed span or substitution validation.
    #[error(transparent)]
    Candidate(#[from] CandidateError),
    /// Checkout supervision failed while running mutation discovery.
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    /// Canonicalizing the checkout root before mutation inventory failed.
    #[error("resolve checkout for mutation inventory")]
    CheckoutResolve {
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Project `.verus-mutants.toml` configured custom campaign oracles unsupported by RTI.
    #[error("custom {key} campaigns need an explicit RTI evidence adapter")]
    CustomCampaignAdapter {
        /// Unsupported configuration key.
        key: CustomCampaignKey,
    },
    /// Mutation inventory reported the same mutant identifier more than once.
    #[error("duplicate inventory entry {id}")]
    DuplicateInventoryEntry {
        /// Duplicated mutant identifier.
        id: MutantId,
    },
    /// `RTI_MUTANTS` environment variable was set to an empty string.
    #[error(
        "RTI_MUTANTS is set to an empty path; point it to the `cargo-verus-mutants` executable or unset it"
    )]
    EmptyRunnerPath,
    /// Project `.verus-mutants.toml` `[verification]` entry was not a TOML table.
    #[error("invalid verification configuration")]
    InvalidVerificationConfig,
    /// Runner stdout could not be parsed as a JSON candidate list.
    #[error("parsing mutant inventory: {diagnostic}")]
    InventoryParse {
        /// Captured process exit status and output streams.
        diagnostic: String,
        /// Underlying JSON deserialization error.
        #[source]
        source: serde_json::Error,
    },
    /// Filesystem or path resolution I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Mutation runner exited with a non-zero status while listing mutants.
    #[error("listing mutants: {diagnostic}")]
    ListingFailed {
        /// Captured process exit status and output streams.
        diagnostic: String,
    },
    /// Temporary evidence directory path was not valid UTF-8.
    #[error("non-UTF8 evidence path")]
    NonUtf8EvidencePath,
    /// Current `rti` executable path was not valid UTF-8.
    #[error("non-UTF8 RTI path")]
    NonUtf8RtiPath,
    /// Explicit `RTI_MUTANTS` path did not exist or lacked execute permissions.
    #[error(
        "mutation runner `{}` (from RTI_MUTANTS) does not exist or is not executable",
        path.display()
    )]
    RunnerNotExecutable {
        /// Resolved runner path.
        path: PathBuf,
    },
    /// Mutation runner executable was not found on `PATH`.
    #[error(
        "mutation runner `{}` ({}expected on PATH) not found; install `cargo-verus-mutants` or set RTI_MUTANTS to its executable path",
        path.display(),
        if *explicit { "from RTI_MUTANTS " } else { "" }
    )]
    RunnerNotFound {
        /// Whether the runner name came from `RTI_MUTANTS`.
        explicit: bool,
        /// Unresolved runner name.
        path: PathBuf,
    },
    /// Project `.verus-mutants.toml` already defined a `rust_mutants` table.
    #[error("project rust_mutants override requires explicit RTI compatibility")]
    RustMutantsOverride,
    /// Parsing `.verus-mutants.toml` failed.
    #[error(transparent)]
    TomlDeserialize(#[from] TomlDeError),
    /// Serializing generated `runner.toml` failed.
    #[error(transparent)]
    TomlSerialize(#[from] TomlSerError),
}

/// The runner process and source attestation belong to the same captured checkout.
pub trait Supervision {
    /// Checkout whose working source and child processes this supervisor observes.
    fn source_root(&self) -> &Path;
    /// Original source tree captured before inventory discovery.
    fn source_tree(&self) -> &GitTreeId;
    /// Run the child with the declared mutation lifecycle under observation.
    ///
    /// # Errors
    /// Returns an error on unexpected writes or an unconfirmed restoration.
    fn invoke_mutator(
        &self,
        command: &mut Command,
        edits: &[Edit],
    ) -> Result<Output, CheckoutError>;
}

impl Supervision for Checkout {
    #[inline]
    fn source_root(&self) -> &Path {
        Self::root(self)
    }
    #[inline]
    fn source_tree(&self) -> &GitTreeId {
        Self::tree(self)
    }
    #[inline]
    fn invoke_mutator(
        &self,
        command: &mut Command,
        edits: &[Edit],
    ) -> Result<Output, CheckoutError> {
        Self::run(self, command, edits)
    }
}

/// Check whether a filesystem path is a regular executable file on Unix.
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Resolve and validate the mutation runner executable before starting coverage or mutation.
///
/// # Errors
/// Returns [`DiscoveryError`] naming the expected binary and `RTI_MUTANTS` when absent.
#[inline]
pub fn preflight_runner(
    requested: Option<&OsStr>,
    search_path: Option<&OsStr>,
) -> Result<PathBuf, DiscoveryError> {
    let explicit = requested.is_some();
    let path = PathBuf::from(requested.unwrap_or_else(|| OsStr::new("cargo-verus-mutants")));
    if path.as_os_str().is_empty() {
        return Err(DiscoveryError::EmptyRunnerPath);
    }
    if path
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        let resolved = absolute(&path)?;
        if !is_executable_file(&resolved) {
            return Err(DiscoveryError::RunnerNotExecutable { path: resolved });
        }
        return Ok(resolved);
    }
    if let Some(paths) = search_path {
        for dir in env::split_paths(paths) {
            let candidate = dir.join(&path);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    Err(DiscoveryError::RunnerNotFound { explicit, path })
}

/// Validate the configured mutation runner against the current environment.
///
/// # Errors
/// Returns [`DiscoveryError`] if `RTI_MUTANTS` or `cargo-verus-mutants` is missing.
#[inline]
pub fn preflight() -> Result<PathBuf, DiscoveryError> {
    preflight_runner(
        env::var_os("RTI_MUTANTS").as_deref(),
        env::var_os("PATH").as_deref(),
    )
}

/// Subcommand action passed to the external `cargo-verus-mutants` runner.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum RunnerAction {
    /// Discover the workspace's complete Verus and Rust mutation inventory.
    #[verin(wire = "list")]
    List,
    /// Execute an in-place mutation campaign for selected mutant identifiers.
    #[verin(wire = "run")]
    Run,
}

/// Oracle callback phase emitted in runner configuration and dispatched by `__oracle`.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum OraclePhase {
    /// Resolve the active ordinary Rust mutation by inspecting the live checkout.
    #[verin(wire = "auto")]
    Auto,
    /// Verify the unmutated baseline for a workspace package.
    #[verin(wire = "baseline")]
    Baseline,
    /// Verify one explicitly named mutant identifier.
    #[verin(wire = "mutant")]
    Mutant,
    /// Resolve the active ordinary Rust mutation in a worker sandbox or verify the worker baseline.
    #[verin(wire = "worker-auto")]
    WorkerAuto,
    /// Verify the unmutated baseline inside a worker sandbox against persisted scopes.
    #[verin(wire = "worker-baseline")]
    WorkerBaseline,
    /// Verify one explicitly named mutant identifier inside a worker sandbox with serialized suites.
    #[verin(wire = "worker-mutant")]
    WorkerMutant,
}

/// Prepare an invocation against this checkout and configuration.
pub(crate) fn runner(
    root: &Path,
    action: RunnerAction,
    config: &Path,
    requested: Option<OsString>,
    verus_threads: Option<NonZeroUsize>,
) -> Result<Command, DiscoveryError> {
    let path = PathBuf::from(requested.unwrap_or_else(|| "cargo-verus-mutants".into()));
    let program = if path
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        absolute(path)?
    } else {
        path
    };
    let mut command = Command::new(program);
    command
        .current_dir(root)
        .arg(action.as_str())
        .arg("--manifest-path")
        .arg(root)
        .arg("--config")
        .arg(config)
        .arg("--json");
    if let Some(limit) = verus_threads {
        command.env("RTI_VERUS_THREADS", limit.to_string());
    }
    Ok(command)
}

/// Install RTI evidence callbacks while preserving project mutation operators.
pub(crate) fn write_config(root: &Path, dir: &Path) -> Result<PathBuf, DiscoveryError> {
    write_config_with_phases(
        root,
        dir,
        OraclePhase::Baseline,
        OraclePhase::Mutant,
        OraclePhase::Auto,
        None,
    )
}

/// Install RTI worker evidence callbacks and scale runner timeouts by `workers` so queueing on
/// `suite-exec.lock` cannot trigger false outer runner timeouts.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "worker runner config is invoked by the parallel coordinator"
    )
)]
pub(crate) fn write_worker_config(
    root: &Path,
    dir: &Path,
    workers: NonZeroUsize,
) -> Result<PathBuf, DiscoveryError> {
    write_config_with_phases(
        root,
        dir,
        OraclePhase::WorkerBaseline,
        OraclePhase::WorkerMutant,
        OraclePhase::WorkerAuto,
        Some(workers),
    )
}

/// Render `runner.toml` with explicit baseline, mutant, and ordinary-Rust oracle phases.
fn write_config_with_phases(
    root: &Path,
    dir: &Path,
    baseline_phase: OraclePhase,
    mutant_phase: OraclePhase,
    auto_phase: OraclePhase,
    timeout_scale: Option<NonZeroUsize>,
) -> Result<PathBuf, DiscoveryError> {
    const DEFAULT_RUNNER_TIMEOUT_SECS: i64 = 240;
    let project = root.join(".verus-mutants.toml");
    let mut config = if project.try_exists()? {
        fs::read_to_string(project)?.parse::<toml::Table>()?
    } else {
        toml::Table::new()
    };
    // Alternate oracles can check a different property entirely. An RTI verdict must use its own evidence.
    for key in [
        CustomCampaignKey::ManualMutant,
        CustomCampaignKey::OperatorOracles,
    ] {
        if config.contains_key(key.as_str()) {
            return Err(DiscoveryError::CustomCampaignAdapter { key });
        }
    }
    let executable = env::current_exe()?;
    let callback = |phase: OraclePhase| -> Result<toml::Value, DiscoveryError> {
        let key = match phase {
            OraclePhase::Auto
            | OraclePhase::Baseline
            | OraclePhase::WorkerAuto
            | OraclePhase::WorkerBaseline => "{package}",
            OraclePhase::Mutant | OraclePhase::WorkerMutant => "{id}",
        };
        Ok(toml::Value::try_from(vec![
            executable.to_str().ok_or(DiscoveryError::NonUtf8RtiPath)?,
            "__oracle",
            dir.to_str().ok_or(DiscoveryError::NonUtf8EvidencePath)?,
            phase.as_str(),
            key,
        ])?)
    };
    let verification = config
        .entry("verification")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or(DiscoveryError::InvalidVerificationConfig)?;
    verification.insert("baseline_command".into(), callback(baseline_phase)?);
    verification.insert("command".into(), callback(mutant_phase)?);
    verification.insert("redundancy_command".into(), callback(mutant_phase)?);
    if let Some(workers) = timeout_scale {
        let scale = i64::try_from(workers.get()).unwrap_or(i64::MAX);
        let base_timeout = verification
            .get("timeout_seconds")
            .and_then(toml::Value::as_integer)
            .filter(|&secs| secs >= 0)
            .unwrap_or(DEFAULT_RUNNER_TIMEOUT_SECS);
        let base_baseline = verification
            .get("baseline_timeout_seconds")
            .and_then(toml::Value::as_integer)
            .filter(|&secs| secs >= 0)
            .unwrap_or(base_timeout);
        let scaled_timeout = if base_timeout == 0 {
            0
        } else {
            base_timeout
                .max(base_baseline)
                .checked_mul(scale)
                .unwrap_or(i64::MAX)
        };
        let scaled_baseline = base_baseline.checked_mul(scale).unwrap_or(i64::MAX);
        verification.insert("timeout_seconds".into(), scaled_timeout.into());
        verification.insert("baseline_timeout_seconds".into(), scaled_baseline.into());
    }
    let mut ordinary = toml::Table::new();
    ordinary.insert("enabled".into(), true.into());
    ordinary.insert(
        "inventory_command".into(),
        toml::Value::try_from([
            "cargo",
            "mutants",
            "--workspace",
            "--all-features",
            "--list",
            "--json",
        ])?,
    );
    let mut oracle = toml::Table::new();
    oracle.insert("kind".into(), "command".into());
    oracle.insert("command".into(), callback(auto_phase)?);
    ordinary.insert("oracle".into(), oracle.into());
    if config.contains_key("rust_mutants") {
        return Err(DiscoveryError::RustMutantsOverride);
    }
    config.insert("rust_mutants".into(), ordinary.into());
    let path = dir.join("runner.toml");
    fs::write(&path, toml::to_string(&config)?)?;
    Ok(path)
}

/// Capture the fork’s complete Verus and ordinary Rust inventory.
///
/// # Errors
/// Returns [`DiscoveryError`] when discovery fails or repeats a mutation ID.
#[inline]
pub fn inventory<Supervisor>(checkout: &Supervisor) -> Result<Vec<Candidate>, DiscoveryError>
where
    Supervisor: Supervision,
{
    let root = checkout
        .source_root()
        .canonicalize()
        .map_err(|source| DiscoveryError::CheckoutResolve { source })?;
    let area = root.join("target/rti");
    fs::create_dir_all(&area)?;
    let temp = tempfile::tempdir_in(area)?;
    let config = write_config(&root, temp.path())?;
    let output = checkout.invoke_mutator(
        &mut runner(
            &root,
            RunnerAction::List,
            &config,
            env::var_os("RTI_MUTANTS"),
            None,
        )?,
        &[],
    )?;
    if !output.status.success() {
        return Err(DiscoveryError::ListingFailed {
            diagnostic: diagnostic(&output),
        });
    }
    let raw_list: Vec<RawCandidate> = serde_json::from_slice(&output.stdout).map_err(|source| {
        DiscoveryError::InventoryParse {
            diagnostic: diagnostic(&output),
            source,
        }
    })?;
    let list = raw_list
        .into_iter()
        .map(Candidate::try_from)
        .collect::<Result<Vec<_>, _>>()?;
    let mut ids = BTreeSet::new();
    for candidate in &list {
        if !ids.insert(&candidate.id) {
            return Err(DiscoveryError::DuplicateInventoryEntry {
                id: candidate.id.clone(),
            });
        }
    }
    Ok(list)
}

/// Combine captured output for reporting a child failure.
pub(crate) fn diagnostic(output: &Output) -> String {
    format!(
        "status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[cfg(test)]
mod tests {
    //! Deterministic execution boundary scenarios.
    mod checkout {
        //! The actual checkout forwards the captured tree and subprocess result.
        mod supervision {
            //! Checkout port obligations.
            mod source_root {
                //! Discovery reads the checkout owned by this supervisor.
                #[test]
                fn checkout_identity() {
                    super::super::super::super::test_support::real_checkout("root");
                }
            }

            mod source_tree {
                //! Captured working bytes agree with Git.
                #[test]
                fn tree_identity() {
                    super::super::super::super::test_support::real_checkout("tree");
                }
            }

            mod invoke_mutator {
                //! Preserve the actual supervised output.
                #[test]
                fn child_result() {
                    super::super::super::super::test_support::real_checkout("run");
                }
            }
        }
    }

    mod preflight_runner {
        #![expect(
            clippy::expect_used,
            reason = "fixture executables must be created cleanly"
        )]
        use super::super::{DiscoveryError, preflight_runner};
        use crate::test_support::write_test_executable;
        use std::ffi::OsStr;
        use std::path::Path;

        #[test]
        fn validates_explicit_and_path_executables_with_actionable_errors() {
            let dir = tempfile::tempdir().expect("tempdir");
            let bin = dir.path().join("cargo-verus-mutants");
            write_test_executable(&bin, "#!/bin/sh\n").expect("script");
            assert_eq!(
                preflight_runner(Some(bin.as_os_str()), None).expect("explicit executable"),
                bin
            );
            assert_eq!(
                preflight_runner(None, Some(dir.path().as_os_str())).expect("PATH executable"),
                bin
            );
            let missing_path = dir.path().join("missing-runner");
            let err_explicit = preflight_runner(Some(missing_path.as_os_str()), None)
                .expect_err("missing explicit runner");
            assert!(err_explicit.to_string().contains("RTI_MUTANTS"));
            assert!(matches!(
                err_explicit,
                super::super::DiscoveryError::RunnerNotExecutable { path }
                    if path == missing_path
            ));
            let err_default =
                preflight_runner(None, Some(OsStr::new(""))).expect_err("missing default runner");
            assert!(
                err_default.to_string().contains("cargo-verus-mutants")
                    && err_default.to_string().contains("RTI_MUTANTS")
            );
            assert!(matches!(
                err_default,
                DiscoveryError::RunnerNotFound { explicit: false, path }
                    if path == Path::new("cargo-verus-mutants")
            ));
            let err_empty =
                preflight_runner(Some(OsStr::new("")), None).expect_err("empty RTI_MUTANTS");
            assert_eq!(
                err_empty.to_string(),
                "RTI_MUTANTS is set to an empty path; point it to the `cargo-verus-mutants` executable or unset it"
            );
            assert!(matches!(
                err_empty,
                super::super::DiscoveryError::EmptyRunnerPath
            ));
        }
    }

    mod write_worker_config {
        #![expect(
            clippy::expect_used,
            reason = "fixture tempdir and TOML parse must succeed"
        )]
        use super::super::{CustomCampaignKey, DiscoveryError, write_worker_config};
        use core::num::NonZeroUsize;
        use std::{env, fs};

        #[test]
        fn installs_full_worker_callback_vectors_and_rejects_disallowed_overrides() {
            let dir = tempfile::tempdir().expect("tempdir");
            let out = dir.path().join("worker-run");
            fs::create_dir_all(&out).expect("worker run dir");
            let four = NonZeroUsize::new(4).expect("4");
            let path = write_worker_config(dir.path(), &out, four).expect("worker config");
            let parsed: toml::Table = fs::read_to_string(&path)
                .expect("read worker config")
                .parse()
                .expect("parse toml");
            let exe = env::current_exe().expect("current exe");
            let exe_str = exe.to_str().expect("utf8 exe");
            let out_str = out.to_str().expect("utf8 out");
            let read_vec = |val: &toml::Value| -> Vec<String> {
                val.as_array()
                    .expect("command array")
                    .iter()
                    .map(|item| item.as_str().expect("command arg").to_owned())
                    .collect()
            };
            let verification = parsed
                .get("verification")
                .and_then(toml::Value::as_table)
                .expect("verification table");
            assert_eq!(
                read_vec(verification.get("baseline_command").expect("baseline")),
                vec![exe_str, "__oracle", out_str, "worker-baseline", "{package}"]
            );
            assert_eq!(
                read_vec(verification.get("command").expect("command")),
                vec![exe_str, "__oracle", out_str, "worker-mutant", "{id}"]
            );
            assert_eq!(
                read_vec(verification.get("redundancy_command").expect("redundancy")),
                vec![exe_str, "__oracle", out_str, "worker-mutant", "{id}"]
            );
            assert_eq!(
                verification
                    .get("timeout_seconds")
                    .and_then(toml::Value::as_integer),
                Some(960)
            );
            assert_eq!(
                verification
                    .get("baseline_timeout_seconds")
                    .and_then(toml::Value::as_integer),
                Some(960)
            );
            let rust_cmd = parsed
                .get("rust_mutants")
                .and_then(|value| value.get("oracle"))
                .and_then(|value| value.get("command"))
                .expect("rust oracle command");
            assert_eq!(
                read_vec(rust_cmd),
                vec![exe_str, "__oracle", out_str, "worker-auto", "{package}"]
            );
            // Disallowed project overrides fail closed identically to serial config.
            fs::write(
                dir.path().join(".verus-mutants.toml"),
                "manual_mutant = {}\n",
            )
            .expect("write custom adapter");
            assert!(matches!(
                write_worker_config(dir.path(), &out, four),
                Err(DiscoveryError::CustomCampaignAdapter {
                    key: CustomCampaignKey::ManualMutant,
                })
            ));
            fs::write(
                dir.path().join(".verus-mutants.toml"),
                "[rust_mutants]\nenabled = false\n",
            )
            .expect("write rust_mutants override");
            assert!(matches!(
                write_worker_config(dir.path(), &out, four),
                Err(DiscoveryError::RustMutantsOverride)
            ));
        }

        #[test]
        fn scales_configured_timeouts_by_workers_and_preserves_explicit_zero() {
            let dir = tempfile::tempdir().expect("tempdir");
            let out = dir.path().join("worker-run");
            fs::create_dir_all(&out).expect("worker run dir");
            let four = NonZeroUsize::new(4).expect("4");
            let assert_scaled = |raw: &str, expected_timeout: i64, expected_baseline: i64| {
                fs::write(dir.path().join(".verus-mutants.toml"), raw).expect("write config");
                let parsed: toml::Table = fs::read_to_string(
                    write_worker_config(dir.path(), &out, four).expect("write worker config"),
                )
                .expect("read config")
                .parse()
                .expect("parse config");
                let ver = parsed
                    .get("verification")
                    .and_then(toml::Value::as_table)
                    .expect("verification table");
                assert_eq!(
                    ver.get("timeout_seconds").and_then(toml::Value::as_integer),
                    Some(expected_timeout)
                );
                assert_eq!(
                    ver.get("baseline_timeout_seconds")
                        .and_then(toml::Value::as_integer),
                    Some(expected_baseline)
                );
            };
            assert_scaled(
                "[verification]\ntimeout_seconds = 30\nbaseline_timeout_seconds = 45\n",
                180,
                180,
            );
            assert_scaled(
                "[verification]\ntimeout_seconds = 60\nbaseline_timeout_seconds = 20\n",
                240,
                80,
            );
            assert_scaled(
                "[verification]\ntimeout_seconds = 0\nbaseline_timeout_seconds = 45\n",
                0,
                180,
            );
            assert_scaled("[verification]\ntimeout_seconds = 0\n", 0, 0);
        }
    }

    mod discovery_error {
        use super::super::DiscoveryError;
        use crate::format_error_chain;
        use std::io;

        #[test]
        fn formats_sources_without_duplicating_causes() {
            use super::super::CustomCampaignKey;
            use std::path::PathBuf;

            let resolve = DiscoveryError::CheckoutResolve {
                source: io::Error::other("missing dir"),
            };
            assert_eq!(
                resolve.to_string(),
                "resolve checkout for mutation inventory"
            );
            let chain = format_error_chain(&resolve);
            assert_eq!(
                chain,
                "resolve checkout for mutation inventory: missing dir"
            );
            assert_eq!(chain.matches("missing dir").count(), 1);
            assert_eq!(
                DiscoveryError::RunnerNotFound {
                    explicit: true,
                    path: PathBuf::from("custom-mutants"),
                }
                .to_string(),
                "mutation runner `custom-mutants` (from RTI_MUTANTS expected on PATH) not found; install `cargo-verus-mutants` or set RTI_MUTANTS to its executable path"
            );
            assert_eq!(
                DiscoveryError::RunnerNotFound {
                    explicit: false,
                    path: PathBuf::from("cargo-verus-mutants"),
                }
                .to_string(),
                "mutation runner `cargo-verus-mutants` (expected on PATH) not found; install `cargo-verus-mutants` or set RTI_MUTANTS to its executable path"
            );
            assert_eq!(
                DiscoveryError::CustomCampaignAdapter {
                    key: CustomCampaignKey::ManualMutant,
                }
                .to_string(),
                "custom manual_mutant campaigns need an explicit RTI evidence adapter"
            );
            assert_eq!(
                DiscoveryError::CustomCampaignAdapter {
                    key: CustomCampaignKey::OperatorOracles,
                }
                .to_string(),
                "custom operator_oracles campaigns need an explicit RTI evidence adapter"
            );
        }
    }

    mod runner {
        #[test]
        fn preserves_program_and_checkout_arguments() {
            super::super::test_support::program("worker");
        }
    }

    mod write_config {
        #[test]
        fn preserves_project_settings_and_installs_callbacks() {
            super::super::test_support::configuration("subject");
        }
    }

    mod diagnostic {
        #[test]
        fn reports_status_and_both_child_streams() {
            super::super::test_support::streams("out", "err", 2);
        }
    }

    mod inventory {
        //! Refuse failed or ambiguous discovery.
        #[test]
        fn resolves_unique_mutations() {
            super::super::test_support::discovery("edge");
        }
        use std::io;

        #[test]
        #[expect(
            clippy::panic_in_result_fn,
            reason = "fixture I/O propagates while command and diagnostic mismatches fail the case"
        )]
        fn rejects_invalid_ranges_after_a_valid_substitution() -> io::Result<()> {
            use super::super::{
                DiscoveryError, Edit, inventory,
                test_support::{Stub, challenge},
            };
            use crate::checkout::CheckoutError;
            use crate::mutation::CandidateError;
            use serde_json::json;
            use std::process::Command;

            let dir = tempfile::tempdir()?;
            let mut valid = challenge("edge").candidate;
            valid.function = Some(String::from("SENTINEL_VALID_FRAGMENT"));
            let physical = dir.path().canonicalize()?;
            let invalid_ranges: [(usize, usize); 3] = [(24, 24), (24, 0), (0, usize::MAX)];
            for (start, end) in invalid_ranges {
                let invalid = json!({
                    "campaign": "rust",
                    "end": end,
                    "file": "src/lib.rs",
                    "function": "edge",
                    "id": "VM-invalid",
                    "original": ">",
                    "package": "demo",
                    "replacement": ">=",
                    "start": start,
                });
                let payload = json!([valid, invalid]).to_string();
                let child = Stub(dir.path(), |command: &mut Command, _: &[Edit]| {
                    assert_eq!(command.get_current_dir(), Some(physical.as_path()));
                    assert_eq!(command.get_args().next(), Some("list".as_ref()));
                    Command::new("sh")
                        .args(["-c", r#"printf '%s' "$1""#, "fixture", &payload])
                        .output()
                        .map_err(CheckoutError::Io)
                });
                let Err(error) = inventory(&child) else {
                    return Err(io::Error::other("invalid range must fail"));
                };
                assert!(
                    !error.to_string().contains("SENTINEL_VALID_FRAGMENT"),
                    "typed candidate error must not leak sibling stdout: {error}"
                );
                assert!(matches!(
                    error,
                    DiscoveryError::Candidate(CandidateError::InvalidByteSpan {
                        start: observed_start,
                        end: observed_end,
                        id,
                    }) if observed_start == start
                        && observed_end == end
                        && id.as_inner() == "VM-invalid"
                ));
            }
            Ok(())
        }
    }

    mod custom_campaign_key {
        //! Wire key formatting for unsupported custom campaign tables.
        mod fmt {
            mod display {
                mod fmt {
                    use crate::discovery::{CustomCampaignKey, DiscoveryError};

                    #[test]
                    fn renders_exact_toml_table_keys() {
                        for (key, expected) in [
                            (CustomCampaignKey::ManualMutant, "manual_mutant"),
                            (CustomCampaignKey::OperatorOracles, "operator_oracles"),
                        ] {
                            assert_eq!(key.to_string(), expected);
                            assert_eq!(
                                DiscoveryError::CustomCampaignAdapter { key }.to_string(),
                                format!(
                                    "custom {expected} campaigns need an explicit RTI evidence adapter"
                                )
                            );
                        }
                    }
                }
            }
        }
    }

    mod preflight {
        //! Controlled subprocess checks for ambient `RTI_MUTANTS` and `PATH` resolution.
        #![expect(
            clippy::expect_used,
            reason = "subprocess preflight fixtures must create scripts and execute cleanly"
        )]
        use crate::test_support::write_test_executable;
        use std::env;
        use std::process::Command;

        const PROBE_OK: &str = "discovery::test_support::assert_preflight_matches_expected";
        const PROBE_MISSING: &str = "discovery::test_support::assert_preflight_reports_missing";

        #[test]
        fn resolves_explicit_rti_mutants_override() {
            let exe = env::current_exe().expect("test binary");
            let dir = tempfile::tempdir().expect("tempdir");
            let explicit_bin = dir.path().join("custom-mutants");
            write_test_executable(&explicit_bin, "#!/bin/sh\n").expect("explicit bin");
            let out = Command::new(&exe)
                .args(["--exact", PROBE_OK, "--ignored"])
                .env("RTI_TEST_PREFLIGHT_EXPECTED", &explicit_bin)
                .env("RTI_MUTANTS", &explicit_bin)
                .env("PATH", "")
                .output()
                .expect("run explicit subprocess");
            assert!(
                out.status.success(),
                "explicit failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        }

        #[test]
        fn falls_back_to_path_when_override_unset() {
            let exe = env::current_exe().expect("test binary");
            let dir = tempfile::tempdir().expect("tempdir");
            let path_bin = dir.path().join("cargo-verus-mutants");
            write_test_executable(&path_bin, "#!/bin/sh\n").expect("path bin");
            let out = Command::new(&exe)
                .args(["--exact", PROBE_OK, "--ignored"])
                .env("RTI_TEST_PREFLIGHT_EXPECTED", &path_bin)
                .env_remove("RTI_MUTANTS")
                .env("PATH", dir.path())
                .output()
                .expect("run PATH subprocess");
            assert!(
                out.status.success(),
                "PATH failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        }

        #[test]
        fn reports_missing_runner_when_absent_from_path() {
            let exe = env::current_exe().expect("test binary");
            let empty_dir = tempfile::tempdir().expect("empty dir");
            let out = Command::new(&exe)
                .args(["--exact", PROBE_MISSING, "--ignored"])
                .env_remove("RTI_MUTANTS")
                .env("PATH", empty_dir.path())
                .output()
                .expect("run missing subprocess");
            assert!(
                out.status.success(),
                "missing failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        }
    }
}

#[cfg(test)]
mod proptests {
    //! Stable properties of dynamically generated mutation identities.
    mod checkout {
        //! Forward distinct source contents and command arguments.
        mod supervision {
            //! Properties of checkout observation.
            mod source_root {
                //! Multiple captures retain their own working directory.
                proptest::proptest! {
                    #![proptest_config(super::super::super::super::test_support::cases(3))]
                    #[test] fn identifies_checkout(name in "[a-z]{1,6}") {super::super::super::super::test_support::real_checkout(&name);}
                }
            }

            mod source_tree {
                //! Match the content-sensitive Git tree independently.
                proptest::proptest! {
                    #![proptest_config(super::super::super::super::test_support::cases(3))]
                    #[test] fn tree_identity(name in "[a-z]{1,6}") {super::super::super::super::test_support::real_checkout(&name);}
                }
            }

            mod invoke_mutator {
                //! Preserve generated subprocess output literally.
                proptest::proptest! {
                    #![proptest_config(super::super::super::super::test_support::cases(3))]
                    #[test] fn child_output(name in "[a-z]{1,6}") {super::super::super::super::test_support::real_checkout(&name);}
                }
            }
        }
    }

    mod preflight_runner {
        #![expect(
            clippy::expect_used,
            reason = "generated fixture executable names are valid path components"
        )]
        use super::super::{DiscoveryError, preflight_runner};
        use crate::test_support::write_test_executable;
        use std::ffi::OsStr;
        use std::path::Path;

        proptest::proptest! {
            #![proptest_config(super::super::test_support::cases(4))]
            #[test]
            fn resolves_generated_executable_and_rejects_missing_names(name in "runner_[a-z]{1,8}") {
                let dir = tempfile::tempdir().expect("tempdir");
                let bin = dir.path().join(&name);
                write_test_executable(&bin, "#!/bin/sh\n").expect("script");
                proptest::prop_assert_eq!(
                    preflight_runner(Some(OsStr::new(&name)), Some(dir.path().as_os_str()))
                        .expect("found on PATH"),
                    bin
                );
                let missing = format!("{name}_missing");
                let err = preflight_runner(Some(OsStr::new(&missing)), Some(dir.path().as_os_str()))
                    .expect_err("missing binary");
                let rendered = err.to_string();
                proptest::prop_assert!(rendered.contains(&missing));
                proptest::prop_assert!(rendered.contains("from RTI_MUTANTS expected on PATH"));
                let matched = matches!(
                    err,
                    DiscoveryError::RunnerNotFound { explicit: true, path }
                        if path == Path::new(&missing)
                );
                proptest::prop_assert!(matched);
            }
        }
    }

    mod runner {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::cases(4))]
            #[test] fn preserves_caller_relative_program(name in "[a-z]{1,12}"){super::super::test_support::program(&name);}
        }
    }

    mod write_config {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::cases(4))]
            #[test] fn preserves_package_and_callback_arguments(name in "[a-z]{1,12}"){super::super::test_support::configuration(&name);}
        }
    }

    mod diagnostic {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::cases(4))]
            #[test] fn separates_arbitrary_child_responses(out in "[a-z]{0,12}",err in "[a-z]{0,12}",code in (u8::MIN..=u8::MAX)){super::super::test_support::streams(&out,&err,i32::from(code));}
        }
    }

    mod inventory {
        //! Scoped identities survive discovery exactly.
        proptest::proptest! {
            #![proptest_config(super::super::test_support::cases(3))]
            #[test] fn inventory_roundtrip(name in "[a-z][a-z0-9]{0,8}"){super::super::test_support::discovery(&name);}
            #[test] fn mixed_ranges(name in "[a-z]{1,12}", offset in 1..=u16::MAX) {
                use super::super::{DiscoveryError, Edit, inventory, test_support::{Stub,challenge,output}};
                use crate::mutation::CandidateError;
                use serde_json::json;
                use std::process::Command;

                let dir=tempfile::tempdir()?;
                let valid=challenge(&name).candidate;
                let start=usize::from(offset);
                let bad_id = format!("invalid-{name}");
                for (left,right) in [(start,start),(start,0),(0,usize::MAX)] {
                    let malformed = json!({
                        "campaign": "rust",
                        "end": right,
                        "file": "src/lib.rs",
                        "function": name,
                        "id": bad_id,
                        "original": ">",
                        "package": "demo",
                        "replacement": ">=",
                        "start": left,
                    });
                    let entries=json!([valid,malformed]);
                    let stub=Stub(dir.path(),|_: &mut Command,_: &[Edit]| Ok(output(0,&entries)));
                    let matched = matches!(
                        inventory(&stub),
                        Err(DiscoveryError::Candidate(CandidateError::InvalidByteSpan {
                            start: observed_start,
                            end: observed_end,
                            id,
                        })) if observed_start == left
                            && observed_end == right
                            && *id.as_inner() == bad_id
                    );
                    proptest::prop_assert!(matched);
                }
            }
        }
    }

    mod custom_campaign_key {
        //! Properties of wire key formatting for unsupported custom campaign tables.
        mod fmt {
            mod display {
                mod fmt {
                    use crate::discovery::{
                        CustomCampaignKey, DiscoveryError, test_support::cases,
                    };
                    use proptest::prelude::*;

                    proptest! {
                        #![proptest_config(cases(8))]
                        #[test]
                        fn matches_expected_toml_table_key_and_error(
                            context in "[a-z]{1,8}",
                        ) {
                            let expected_keys = [
                                (CustomCampaignKey::ManualMutant, "manual_mutant"),
                                (CustomCampaignKey::OperatorOracles, "operator_oracles"),
                            ];
                            for (key, expected) in expected_keys {
                                prop_assert_eq!(key.to_string(), expected);
                                prop_assert_eq!(
                                    format!("{context}:{key}"),
                                    format!("{context}:{expected}")
                                );
                                prop_assert_eq!(
                                    DiscoveryError::CustomCampaignAdapter { key }.to_string(),
                                    format!(
                                        "custom {expected} campaigns need an explicit RTI evidence adapter"
                                    )
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod preflight {
        //! Subprocess-isolated properties for `RTI_MUTANTS` and `PATH` resolution.
        #![expect(
            clippy::expect_used,
            reason = "subprocess preflight fixtures must execute cleanly"
        )]
        use crate::test_support::write_test_executable;
        use proptest::prelude::*;
        use std::env;
        use std::fs;
        use std::process::Command;

        const PROBE_OK: &str = "discovery::test_support::assert_preflight_matches_expected";
        const PROBE_MISSING: &str = "discovery::test_support::assert_preflight_reports_missing";

        proptest! {
            #![proptest_config(super::super::test_support::cases(3))]
            #[test]
            fn resolves_generated_explicit_runner_via_subprocess_env(
                bin_name in "mutants_[a-z]{1,8}",
            ) {
                let exe = env::current_exe().expect("test binary");
                let dir = tempfile::tempdir().expect("tempdir");
                let bin = dir.path().join(&bin_name);
                write_test_executable(&bin, "#!/bin/sh\n").expect("write bin");
                let out = Command::new(&exe)
                    .args(["--exact", PROBE_OK, "--ignored"])
                    .env("RTI_TEST_PREFLIGHT_EXPECTED", &bin)
                    .env("RTI_MUTANTS", &bin)
                    .env("PATH", "")
                    .output()
                    .expect("run subprocess");
                prop_assert!(
                    out.status.success(),
                    "subprocess failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }

            #[test]
            fn resolves_path_fallback_in_generated_subdir(sub in "bin_[a-z]{1,6}") {
                let exe = env::current_exe().expect("test binary");
                let dir = tempfile::tempdir().expect("tempdir");
                let bin_dir = dir.path().join(&sub);
                fs::create_dir_all(&bin_dir).expect("mkdir bin_dir");
                let path_bin = bin_dir.join("cargo-verus-mutants");
                write_test_executable(&path_bin, "#!/bin/sh\n").expect("write path bin");
                let out = Command::new(&exe)
                    .args(["--exact", PROBE_OK, "--ignored"])
                    .env("RTI_TEST_PREFLIGHT_EXPECTED", &path_bin)
                    .env_remove("RTI_MUTANTS")
                    .env("PATH", &bin_dir)
                    .output()
                    .expect("run PATH subprocess");
                prop_assert!(
                    out.status.success(),
                    "PATH subprocess failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }

            #[test]
            fn reports_missing_runner_for_empty_generated_path_dir(sub in "empty_[a-z]{1,6}") {
                let exe = env::current_exe().expect("test binary");
                let dir = tempfile::tempdir().expect("tempdir");
                let empty_dir = dir.path().join(&sub);
                fs::create_dir_all(&empty_dir).expect("mkdir empty_dir");
                let out = Command::new(&exe)
                    .args(["--exact", PROBE_MISSING, "--ignored"])
                    .env_remove("RTI_MUTANTS")
                    .env("PATH", &empty_dir)
                    .output()
                    .expect("run missing subprocess");
                prop_assert!(
                    out.status.success(),
                    "missing subprocess failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }
        }
    }

    mod write_worker_config {
        #![expect(
            clippy::expect_used,
            reason = "generated directory names create valid TOML configurations"
        )]
        use super::super::write_worker_config;
        use core::num::NonZeroUsize;
        use proptest::prelude::*;
        use std::{env, fs};

        const MIN_WORKERS: usize = 2;
        const MAX_WORKERS: usize = 8;
        const MIN_TIMEOUT: u32 = 0;
        const MAX_TIMEOUT: u32 = 300;

        proptest! {
            #![proptest_config(super::super::test_support::cases(8))]
            #[test]
            fn binds_worker_directory_and_full_worker_callback_vectors(
                name in "w_[a-z0-9]{1,10}",
                workers_raw in MIN_WORKERS..=MAX_WORKERS,
                timeout in MIN_TIMEOUT..=MAX_TIMEOUT,
                baseline in MIN_TIMEOUT..=MAX_TIMEOUT,
            ) {
                let dir = tempfile::tempdir().expect("tempdir");
                let worker_dir = dir.path().join(&name);
                fs::create_dir_all(&worker_dir).expect("worker dir");
                fs::write(
                    dir.path().join(".verus-mutants.toml"),
                    format!(
                        "[verification]\ntimeout_seconds = {timeout}\nbaseline_timeout_seconds = {baseline}\n"
                    ),
                )
                .expect("write timeout");
                let workers = NonZeroUsize::new(workers_raw).expect("positive workers");
                let config_path =
                    write_worker_config(dir.path(), &worker_dir, workers).expect("worker config");
                let parsed: toml::Table = fs::read_to_string(config_path)
                    .expect("read config")
                    .parse()
                    .expect("parse toml");
                let exe = env::current_exe().expect("exe");
                let exe_str = exe.to_str().expect("utf8 exe");
                let expected_dir = worker_dir.to_str().expect("utf8 dir");
                let read_vec = |val: &toml::Value| -> Vec<String> {
                    val.as_array()
                        .expect("array")
                        .iter()
                        .map(|item| item.as_str().expect("str").to_owned())
                        .collect()
                };
                let verification = parsed
                    .get("verification")
                    .and_then(toml::Value::as_table)
                    .expect("verification");
                prop_assert_eq!(
                    read_vec(verification.get("baseline_command").expect("baseline")),
                    vec![exe_str, "__oracle", expected_dir, "worker-baseline", "{package}"]
                );
                prop_assert_eq!(
                    read_vec(verification.get("command").expect("command")),
                    vec![exe_str, "__oracle", expected_dir, "worker-mutant", "{id}"]
                );
                prop_assert_eq!(
                    read_vec(verification.get("redundancy_command").expect("redundancy")),
                    vec![exe_str, "__oracle", expected_dir, "worker-mutant", "{id}"]
                );
                let workers_i64 = i64::try_from(workers_raw).expect("fits i64");
                let expected_timeout = if timeout == 0 {
                    0
                } else {
                    i64::from(timeout.max(baseline))
                        .checked_mul(workers_i64)
                        .expect("bounded")
                };
                let expected_baseline = i64::from(baseline)
                    .checked_mul(workers_i64)
                    .expect("bounded");
                prop_assert_eq!(
                    verification
                        .get("timeout_seconds")
                        .and_then(toml::Value::as_integer),
                    Some(expected_timeout)
                );
                prop_assert_eq!(
                    verification
                        .get("baseline_timeout_seconds")
                        .and_then(toml::Value::as_integer),
                    Some(expected_baseline)
                );
                let rust_cmd = parsed
                    .get("rust_mutants")
                    .and_then(|value| value.get("oracle"))
                    .and_then(|value| value.get("command"))
                    .expect("rust oracle");
                prop_assert_eq!(
                    read_vec(rust_cmd),
                    vec![exe_str, "__oracle", expected_dir, "worker-auto", "{package}"]
                );
            }
        }
    }
}
