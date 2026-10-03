//! Exercises private-root refusals through the Cargo-built public executable.
#![expect(
    clippy::inline_modules,
    reason = "the process contracts retain the production module and public function namespaces"
)]
#![expect(
    clippy::implicit_return,
    reason = "test arrangement and assertions use expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible setup and process observation propagate errors"
)]

use clap as _;
use fixture_harness as _;
use proc_macro2 as _;
use rust_test_isolator as _;
#[cfg(unix)]
use rustix as _;
use serde as _;
#[cfg(unix)]
use signal_hook as _;
use syn as _;
use toml as _;

#[cfg(test)]
mod pipeline {
    mod fixture {
        use std::fs;
        use std::io;
        use std::path::{Path, PathBuf};
        use std::process::Command;
        use tempfile::{TempDir, tempdir};

        pub(super) const REPOSITORY_EXIT: i32 = 3;
        pub(super) const SELECTOR_EXIT: i32 = 4;
        pub(super) const SELECTOR: &str = "Git selector is unusable: selector \"HEAD...\" is unsupported: three-dot ranges are outside the initial selector language";
        pub(super) const BRACES: &str = "the invocation-owned output root could not be created: the temporary directory path contains Cargo build-directory template braces; use a temporary directory without { or }";

        /// Arranges one private native parent and one configured public command.
        pub(super) fn setup(segment: &str) -> io::Result<(TempDir, PathBuf, Command)> {
            let fixture = tempdir()?;
            let parent = fixture.path().join(segment);
            fs::create_dir_all(&parent)?;
            let command = command(&parent, fixture.path());
            Ok((fixture, parent, command))
        }

        /// Configures the executable from this exact Cargo compilation.
        pub(super) fn command(parent: &Path, workspace: &Path) -> Command {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"));
            command
                .args(["HEAD...", "--jobs", "1"])
                .current_dir(workspace)
                .env("TMPDIR", parent)
                .env("TMP", parent)
                .env("TEMP", parent);
            command
        }

        /// Arranges the complete public refusal record and diagnostic bytes.
        pub(super) fn refusal(
            class: &str,
            stage: &str,
            detail: &str,
        ) -> Result<(Vec<u8>, Vec<u8>), serde_json::Error> {
            use serde_json::json;
            let jobs: usize = 1;
            let schema_version: u8 = 13;
            #[expect(
                clippy::disallowed_methods,
                reason = "serde_json's macro unwrap serializes only infallible scalar and object values"
            )]
            let expected = json!({
                "event": "invocation_failure",
                "fail_fast": false,
                "failure": {
                    "cause": "open",
                    "class": class,
                    "detail": detail,
                    "kind": "refusal",
                    "stage": stage,
                },
                "jobs": jobs,
                "mode": "test",
                "phase": "pre_plan",
                "retained_artifacts": [],
                "schema_version": schema_version,
                "selection": {"kind": "change", "queries": [], "selector": "HEAD..."},
                "termination": "failed",
                "verbose": false,
            });
            let report = serde_json::to_string(&expected)?;
            Ok((format!("{report}\n").into_bytes(), format!("rust-test-isolator: invocation failed before planning\nrust-test-isolator: {detail}\n").into_bytes()))
        }
    }

    mod tests {
        mod run_cancellable {
            use crate::pipeline::fixture;
            use core::error::Error;
            use serde_json::Value;
            use std::fs;
            use std::io;

            #[test]
            #[expect(
                clippy::panic_in_result_fn,
                reason = "exact public result assertions follow fallible process arrangement"
            )]
            fn refuses_cargo_cache_home_template_before_preflight() -> Result<(), Box<dyn Error>> {
                let (_fixture, parent, mut command) = fixture::setup("{cargo-cache-home}")?;
                let (stdout, stderr) =
                    fixture::refusal("repository", "preflight", fixture::BRACES)?;

                let output = command.output()?;

                assert_eq!(
                    (output.status.code(), output.stdout, output.stderr),
                    (Some(fixture::REPOSITORY_EXIT), stdout, stderr)
                );
                assert_eq!(fs::read_dir(&parent)?.count(), 0);
                Ok(())
            }

            #[test]
            #[expect(
                clippy::panic_in_result_fn,
                reason = "exact public result assertions follow fallible process arrangement"
            )]
            fn refuses_workspace_root_template_before_preflight() -> Result<(), Box<dyn Error>> {
                let (_fixture, parent, mut command) = fixture::setup("{workspace-root}")?;
                let (stdout, stderr) =
                    fixture::refusal("repository", "preflight", fixture::BRACES)?;

                let output = command.output()?;

                assert_eq!(
                    (output.status.code(), output.stdout, output.stderr),
                    (Some(fixture::REPOSITORY_EXIT), stdout, stderr)
                );
                assert_eq!(fs::read_dir(&parent)?.count(), 0);
                Ok(())
            }

            #[test]
            #[expect(
                clippy::panic_in_result_fn,
                reason = "exact public result assertions follow fallible process arrangement"
            )]
            fn refuses_workspace_path_hash_template_before_preflight() -> Result<(), Box<dyn Error>>
            {
                let (_fixture, parent, mut command) = fixture::setup("{workspace-path-hash}")?;
                let (stdout, stderr) =
                    fixture::refusal("repository", "preflight", fixture::BRACES)?;

                let output = command.output()?;

                assert_eq!(
                    (output.status.code(), output.stdout, output.stderr),
                    (Some(fixture::REPOSITORY_EXIT), stdout, stderr)
                );
                assert_eq!(fs::read_dir(&parent)?.count(), 0);
                Ok(())
            }

            #[test]
            #[expect(
                clippy::panic_in_result_fn,
                reason = "exact public result assertions follow fallible process arrangement"
            )]
            fn refuses_unknown_template_before_preflight() -> Result<(), Box<dyn Error>> {
                let (_fixture, parent, mut command) = fixture::setup("{other}")?;
                let (stdout, stderr) =
                    fixture::refusal("repository", "preflight", fixture::BRACES)?;

                let output = command.output()?;

                assert_eq!(
                    (output.status.code(), output.stdout, output.stderr),
                    (Some(fixture::REPOSITORY_EXIT), stdout, stderr)
                );
                assert_eq!(fs::read_dir(&parent)?.count(), 0);
                Ok(())
            }

            #[test]
            #[expect(
                clippy::panic_in_result_fn,
                reason = "exact public result assertions follow fallible process arrangement"
            )]
            fn refuses_an_open_template_brace_before_preflight() -> Result<(), Box<dyn Error>> {
                let (_fixture, parent, mut command) = fixture::setup("{")?;
                let (stdout, stderr) =
                    fixture::refusal("repository", "preflight", fixture::BRACES)?;

                let output = command.output()?;

                assert_eq!(
                    (output.status.code(), output.stdout, output.stderr),
                    (Some(fixture::REPOSITORY_EXIT), stdout, stderr)
                );
                assert_eq!(fs::read_dir(&parent)?.count(), 0);
                Ok(())
            }

            #[test]
            #[expect(
                clippy::panic_in_result_fn,
                reason = "exact public result assertions follow fallible process arrangement"
            )]
            fn refuses_a_close_template_brace_before_preflight() -> Result<(), Box<dyn Error>> {
                let (_fixture, parent, mut command) = fixture::setup("}")?;
                let (stdout, stderr) =
                    fixture::refusal("repository", "preflight", fixture::BRACES)?;

                let output = command.output()?;

                assert_eq!(
                    (output.status.code(), output.stdout, output.stderr),
                    (Some(fixture::REPOSITORY_EXIT), stdout, stderr)
                );
                assert_eq!(fs::read_dir(&parent)?.count(), 0);
                Ok(())
            }

            #[cfg(unix)]
            #[test]
            #[expect(
                clippy::panic_in_result_fn,
                reason = "exact public result assertions follow fallible process arrangement"
            )]
            fn refuses_an_unrepresentable_temporary_root_before_preflight()
            -> Result<(), Box<dyn Error>> {
                let (_fixture, parent, mut command) = fixture::setup("native\\segment")?;

                let output = command.output()?;

                let report: Value = serde_json::from_slice(&output.stdout)?;
                let detail = report
                    .get("failure")
                    .and_then(|failure| failure.get("detail"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| io::Error::other("the refusal must retain its native parent"))?;
                let prefix = format!("the directory {}/rust-test-isolator-", parent.display());
                let token = detail
                    .strip_prefix(&prefix)
                    .and_then(|rest| rest.strip_suffix(" is not a usable absolute path"))
                    .ok_or_else(|| {
                        io::Error::other("the refusal must retain its exact parent and cause")
                    })?;
                assert_eq!(token.len(), 6);
                assert!(token.bytes().all(|byte| byte.is_ascii_alphanumeric()));
                let (stdout, stderr) = fixture::refusal(
                    "repository",
                    "preflight",
                    &format!("{prefix}{token} is not a usable absolute path"),
                )?;
                assert_eq!(
                    (output.status.code(), output.stdout, output.stderr),
                    (Some(fixture::REPOSITORY_EXIT), stdout, stderr)
                );
                assert_eq!(fs::read_dir(&parent)?.count(), 0);
                Ok(())
            }

            #[cfg(unix)]
            #[test]
            #[expect(
                clippy::panic_in_result_fn,
                reason = "exact public result assertions follow fallible process arrangement"
            )]
            fn admits_a_cargo_literal_alias_to_a_braced_parent() -> Result<(), Box<dyn Error>> {
                use std::os::unix::fs::symlink;

                let (fixture, parent, _) = fixture::setup("{cargo-cache-home}")?;
                let alias = fixture.path().join("brace-free");
                symlink(&parent, &alias)?;
                let mut command = fixture::command(&alias, fixture.path());
                let (stdout, stderr) = fixture::refusal("selector", "selector", fixture::SELECTOR)?;

                let output = command.output()?;

                assert_eq!(
                    (output.status.code(), output.stdout, output.stderr),
                    (Some(fixture::SELECTOR_EXIT), stdout, stderr)
                );
                assert_eq!(fs::read_dir(&parent)?.count(), 0);
                assert_eq!(fs::read_link(&alias)?, parent);
                Ok(())
            }
        }
    }

    mod proptests {
        mod run_cancellable {
            use crate::pipeline::fixture;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;
            #[cfg(unix)]
            use serde_json::Value;
            use std::fs;
            use std::io;

            proptest! {
                #![proptest_config(ProptestConfig {
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(env!("CARGO_MANIFEST_DIR"), "/proptest-regressions/rust_test_isolator.txt")))),
                    ..ProptestConfig::default()
                })]
                #[test]
                fn admits_every_generated_literal_root(prefix in "[a-z]{0,12}", suffix in "[a-z]{0,12}") {
                    let (_fixture, parent, mut command) = fixture::setup(&format!("a{prefix}{suffix}"))?;
                    let (stdout, stderr) = fixture::refusal("selector", "selector", fixture::SELECTOR)?;

                    let output = command.output()?;

                    prop_assert_eq!((output.status.code(), output.stdout, output.stderr), (Some(fixture::SELECTOR_EXIT), stdout, stderr));
                    prop_assert_eq!(fs::read_dir(&parent)?.count(), 0);
                }

                #[test]
                fn refuses_every_generated_template_root(prefix in "[a-z]{0,12}", suffix in "[a-z]{0,12}", brace in prop_oneof![Just("{"), Just("}")]) {
                    let (_fixture, parent, mut command) = fixture::setup(&format!("a{prefix}{brace}{suffix}"))?;
                    let (stdout, stderr) = fixture::refusal("repository", "preflight", fixture::BRACES)?;

                    let output = command.output()?;

                    prop_assert_eq!((output.status.code(), output.stdout, output.stderr), (Some(fixture::REPOSITORY_EXIT), stdout, stderr));
                    prop_assert_eq!(fs::read_dir(&parent)?.count(), 0);
                }
            }

            #[cfg(unix)]
            proptest! {
                #![proptest_config(ProptestConfig {
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(env!("CARGO_MANIFEST_DIR"), "/proptest-regressions/rust_test_isolator.txt")))),
                    ..ProptestConfig::default()
                })]
                #[test]
                fn refuses_every_generated_unrepresentable_temporary_root(prefix in "[a-z]{0,12}", suffix in "[a-z]{0,12}") {
                    let (_fixture, parent, mut command) = fixture::setup(&format!("a{prefix}\\{suffix}"))?;

                    let output = command.output()?;

                    let report: Value = serde_json::from_slice(&output.stdout)?;
                    let detail = report.get("failure").and_then(|failure| failure.get("detail")).and_then(Value::as_str).ok_or_else(|| io::Error::other("the refusal must retain its native parent"))?;
                    let expected_prefix = format!("the directory {}/rust-test-isolator-", parent.display());
                    let token = detail.strip_prefix(&expected_prefix).and_then(|rest| rest.strip_suffix(" is not a usable absolute path")).ok_or_else(|| io::Error::other("the refusal must retain its exact parent and cause"))?;
                    prop_assert_eq!(token.len(), 6);
                    prop_assert!(token.bytes().all(|byte| byte.is_ascii_alphanumeric()));
                    let (stdout, stderr) = fixture::refusal("repository", "preflight", &format!("{expected_prefix}{token} is not a usable absolute path"))?;
                    prop_assert_eq!((output.status.code(), output.stdout, output.stderr), (Some(fixture::REPOSITORY_EXIT), stdout, stderr));
                    prop_assert_eq!(fs::read_dir(&parent)?.count(), 0);
                }
            }
        }
    }
}
