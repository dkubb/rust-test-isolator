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
use crate::mutation::Candidate;
use anyhow::{Context as _, Result, ensure};
use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf, absolute};
use std::process::{Command, Output};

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
/// Returns an actionable diagnostic naming the expected binary and `RTI_MUTANTS` when absent.
#[inline]
pub fn preflight_runner(requested: Option<&OsStr>, search_path: Option<&OsStr>) -> Result<PathBuf> {
    let explicit = requested.is_some();
    let path = PathBuf::from(requested.unwrap_or_else(|| OsStr::new("cargo-verus-mutants")));
    ensure!(
        !path.as_os_str().is_empty(),
        "RTI_MUTANTS is set to an empty path; point it to the `cargo-verus-mutants` executable or unset it"
    );
    if path
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        let resolved = absolute(&path)?;
        ensure!(
            is_executable_file(&resolved),
            "mutation runner `{}` (from RTI_MUTANTS) does not exist or is not executable",
            resolved.display()
        );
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
    let source = if explicit { "from RTI_MUTANTS " } else { "" };
    anyhow::bail!(
        "mutation runner `{}` ({source}expected on PATH) not found; install `cargo-verus-mutants` or set RTI_MUTANTS to its executable path",
        path.display()
    );
}

/// Validate the configured mutation runner against the current environment.
///
/// # Errors
/// Returns an actionable error if `RTI_MUTANTS` or `cargo-verus-mutants` is missing.
#[inline]
pub fn preflight() -> Result<PathBuf> {
    preflight_runner(
        env::var_os("RTI_MUTANTS").as_deref(),
        env::var_os("PATH").as_deref(),
    )
}

/// Prepare an invocation against this checkout and configuration.
pub(crate) fn runner(
    root: &Path,
    action: &str,
    config: &Path,
    requested: Option<OsString>,
) -> Result<Command> {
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
        .arg(action)
        .arg("--manifest-path")
        .arg(root)
        .arg("--config")
        .arg(config)
        .arg("--json");
    Ok(command)
}

/// Install RTI evidence callbacks while preserving project mutation operators.
pub(crate) fn write_config(root: &Path, dir: &Path) -> Result<PathBuf> {
    let project = root.join(".verus-mutants.toml");
    let mut config = if project.try_exists()? {
        fs::read_to_string(project)?.parse::<toml::Table>()?
    } else {
        toml::Table::new()
    };
    // Alternate oracles can check a different property entirely. An RTI verdict must use its own evidence.
    for key in ["manual_mutant", "operator_oracles"] {
        ensure!(
            !config.contains_key(key),
            "custom {key} campaigns need an explicit RTI evidence adapter"
        );
    }
    let executable = env::current_exe()?;
    let callback = |phase, key| -> Result<toml::Value> {
        Ok(toml::Value::try_from(vec![
            executable.to_str().context("non-UTF8 RTI path")?,
            "__oracle",
            dir.to_str().context("non-UTF8 evidence path")?,
            phase,
            key,
        ])?)
    };
    let verification = config
        .entry("verification")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .context("invalid verification configuration")?;
    verification.insert(
        "baseline_command".into(),
        callback("baseline", "{package}")?,
    );
    verification.insert("command".into(), callback("mutant", "{id}")?);
    verification.insert("redundancy_command".into(), callback("mutant", "{id}")?);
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
    oracle.insert("command".into(), callback("auto", "{package}")?);
    ordinary.insert("oracle".into(), oracle.into());
    ensure!(
        !config.contains_key("rust_mutants"),
        "project rust_mutants override requires explicit RTI compatibility"
    );
    config.insert("rust_mutants".into(), ordinary.into());
    let path = dir.join("runner.toml");
    fs::write(&path, toml::to_string(&config)?)?;
    Ok(path)
}

/// Capture the fork’s complete Verus and ordinary Rust inventory.
///
/// # Errors
/// Returns an error when discovery fails or repeats a mutation ID.
#[inline]
pub fn inventory<Supervisor>(checkout: &Supervisor) -> Result<Vec<Candidate>>
where
    Supervisor: Supervision,
{
    let root = checkout
        .source_root()
        .canonicalize()
        .context("resolve checkout for mutation inventory")?;
    let area = root.join("target/rti");
    fs::create_dir_all(&area)?;
    let temp = tempfile::tempdir_in(area)?;
    let config = write_config(&root, temp.path())?;
    let output = checkout.invoke_mutator(
        &mut runner(&root, "list", &config, env::var_os("RTI_MUTANTS"))?,
        &[],
    )?;
    ensure!(
        output.status.success(),
        "listing mutants: {}",
        diagnostic(&output)
    );
    let list: Vec<Candidate> = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("parsing mutant inventory: {}", diagnostic(&output)))?;
    let mut ids = BTreeSet::new();
    for candidate in &list {
        candidate.validate()?;
        ensure!(
            ids.insert(&candidate.id),
            "duplicate inventory entry {}",
            candidate.id
        );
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
        use super::super::preflight_runner;
        use std::ffi::OsStr;
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;

        #[test]
        fn validates_explicit_and_path_executables_with_actionable_errors() {
            let dir = tempfile::tempdir().expect("tempdir");
            let bin = dir.path().join("cargo-verus-mutants");
            fs::write(&bin, "#!/bin/sh\n").expect("script");
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).expect("chmod");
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
                .expect_err("missing explicit runner")
                .to_string();
            assert!(err_explicit.contains("RTI_MUTANTS"), "{err_explicit}");
            let err_default = preflight_runner(None, Some(OsStr::new("")))
                .expect_err("missing default runner")
                .to_string();
            assert!(
                err_default.contains("cargo-verus-mutants") && err_default.contains("RTI_MUTANTS"),
                "{err_default}"
            );
            let err_empty = preflight_runner(Some(OsStr::new("")), None)
                .expect_err("empty RTI_MUTANTS")
                .to_string();
            assert!(err_empty.contains("RTI_MUTANTS"), "{err_empty}");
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
                Edit, inventory,
                test_support::{Stub, challenge},
            };
            use crate::checkout::CheckoutError;
            use crate::mutation::MutantId;
            use serde_json::json;
            use std::process::Command;

            let dir = tempfile::tempdir()?;
            let valid = challenge("edge").candidate;
            let physical = dir.path().canonicalize()?;
            for (start, end) in [(24, 24), (24, 0), (0, usize::MAX)] {
                let mut invalid = valid.clone();
                invalid.id =
                    MutantId::try_new("VM-invalid".to_owned()).map_err(io::Error::other)?;
                invalid.start = start;
                invalid.end = end;
                let payload = json!([valid, invalid]).to_string();
                let child = Stub(dir.path(), |command: &mut Command, _: &[Edit]| {
                    assert_eq!(command.get_current_dir(), Some(physical.as_path()));
                    assert_eq!(command.get_args().next(), Some("list".as_ref()));
                    Command::new("sh")
                        .args(["-c", r#"printf '%s' "$1""#, "fixture", &payload])
                        .output()
                        .map_err(CheckoutError::Io)
                });
                let error = inventory(&child).err().map(|error| error.to_string());
                assert_eq!(
                    error,
                    Some(format!("invalid byte span {start}..{end} for VM-invalid"))
                );
            }
            Ok(())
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
        use super::super::preflight_runner;
        use std::ffi::OsStr;
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;

        proptest::proptest! {
            #![proptest_config(super::super::test_support::cases(4))]
            #[test]
            fn resolves_generated_executable_and_rejects_missing_names(name in "runner_[a-z]{1,8}") {
                let dir = tempfile::tempdir().expect("tempdir");
                let bin = dir.path().join(&name);
                fs::write(&bin, "#!/bin/sh\n").expect("script");
                fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).expect("chmod");
                proptest::prop_assert_eq!(
                    preflight_runner(Some(OsStr::new(&name)), Some(dir.path().as_os_str()))
                        .expect("found on PATH"),
                    bin
                );
                let missing = format!("{name}_missing");
                let err = preflight_runner(Some(OsStr::new(&missing)), Some(dir.path().as_os_str()))
                    .expect_err("missing binary")
                    .to_string();
                proptest::prop_assert!(err.contains(&missing) && err.contains("RTI_MUTANTS"));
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
                use super::super::{Edit, inventory, test_support::{Stub,challenge,output}};
                use crate::mutation::MutantId;
                use serde_json::json;
                use std::io;
                use std::process::Command;

                let dir=tempfile::tempdir()?;
                let valid=challenge(&name).candidate;
                let start=usize::from(offset);
                let mut malformed=valid.clone(); malformed.id=MutantId::try_new(format!("invalid-{name}")).map_err(io::Error::other)?;
                for (left,right) in [(start,start),(start,0),(0,usize::MAX)] {
                    malformed.start=left; malformed.end=right;
                    let entries=json!([valid,malformed]);
                    let stub=Stub(dir.path(),|_: &mut Command,_: &[Edit]| Ok(output(0,&entries)));
                    let error=inventory(&stub).err().map(|error| error.to_string());
                    proptest::prop_assert_eq!(error,
                        Some(format!("invalid byte span {left}..{right} for {}",malformed.id)));
                }
            }
        }
    }
}
