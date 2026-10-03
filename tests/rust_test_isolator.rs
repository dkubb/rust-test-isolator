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
        #[cfg(unix)]
        pub(super) const REPOSITORY_EXIT: i32 = 3;
        pub(super) const SELECTOR_EXIT: i32 = 4;
        pub(super) const SELECTOR: &str = "Git selector is unusable: selector \"HEAD...\" is unsupported: three-dot ranges are outside the initial selector language";
    }

    mod tests {
        #[cfg(unix)]
        mod run_cancellable {
            use crate::pipeline::fixture;
            use core::error::Error;
            use serde_json::Value;
            use serde_json::json;
            use std::fs;
            use std::io;
            use std::process::Command;

            #[cfg(unix)]
            #[test]
            #[expect(
                clippy::panic_in_result_fn,
                reason = "exact public result assertions follow fallible process arrangement"
            )]
            fn refuses_an_unrepresentable_temporary_root_before_preflight()
            -> Result<(), Box<dyn Error>> {
                let fixture = tempfile::tempdir()?;
                let parent = fixture.path().join("native\\segment");
                fs::create_dir_all(&parent)?;
                let mut command = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"));
                command
                    .args(["HEAD...", "--jobs", "1"])
                    .current_dir(fixture.path())
                    .env("TMPDIR", &parent)
                    .env("TMP", &parent)
                    .env("TEMP", &parent);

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
                let class = "repository";
                let stage = "preflight";
                let expected_detail = format!("{prefix}{token} is not a usable absolute path");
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
                        "detail": expected_detail,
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
                let expected_report = serde_json::to_string(&expected)?;
                let stdout = format!("{expected_report}\n").into_bytes();
                let stderr = format!("rust-test-isolator: invocation failed before planning\nrust-test-isolator: {expected_detail}\n").into_bytes();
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

                let fixture = tempfile::tempdir()?;
                let parent = fixture.path().join("{cargo-cache-home}");
                fs::create_dir_all(&parent)?;
                let alias = fixture.path().join("brace-free");
                symlink(&parent, &alias)?;
                let mut command = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"));
                command
                    .args(["HEAD...", "--jobs", "1"])
                    .current_dir(fixture.path())
                    .env("TMPDIR", &alias)
                    .env("TMP", &alias)
                    .env("TEMP", &alias);
                let class = "selector";
                let stage = "selector";
                let detail = fixture::SELECTOR;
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
                let stdout = format!("{report}\n").into_bytes();
                let stderr = format!("rust-test-isolator: invocation failed before planning\nrust-test-isolator: {detail}\n").into_bytes();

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
            use serde_json::json;
            use std::fs;
            #[cfg(unix)]
            use std::io;
            use std::process::Command;

            proptest! {
                #![proptest_config(ProptestConfig {
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(env!("CARGO_MANIFEST_DIR"), "/proptest-regressions/rust_test_isolator.txt")))),
                    ..ProptestConfig::default()
                })]
                #[test]
                fn admits_every_generated_literal_root(prefix in "[a-z]{0,12}", suffix in "[a-z]{0,12}") {
                    let fixture = tempfile::tempdir()?;
                    let parent = fixture.path().join(format!("a{prefix}{suffix}"));
                    fs::create_dir_all(&parent)?;
                    let mut command = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"));
                    command.args(["HEAD...", "--jobs", "1"])
                        .current_dir(fixture.path())
                        .env("TMPDIR", &parent).env("TMP", &parent).env("TEMP", &parent);
                    let class = "selector";
                    let stage = "selector";
                    let detail = fixture::SELECTOR;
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
                    let stdout = format!("{report}\n").into_bytes();
                    let stderr = format!("rust-test-isolator: invocation failed before planning\nrust-test-isolator: {detail}\n").into_bytes();

                    let output = command.output()?;

                    prop_assert_eq!((output.status.code(), output.stdout, output.stderr), (Some(fixture::SELECTOR_EXIT), stdout, stderr));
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
                    let fixture = tempfile::tempdir()?;
                    let parent = fixture.path().join(format!("a{prefix}\\{suffix}"));
                    fs::create_dir_all(&parent)?;
                    let mut command = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"));
                    command.args(["HEAD...", "--jobs", "1"])
                        .current_dir(fixture.path())
                        .env("TMPDIR", &parent).env("TMP", &parent).env("TEMP", &parent);

                    let output = command.output()?;

                    let report: Value = serde_json::from_slice(&output.stdout)?;
                    let detail = report.get("failure").and_then(|failure| failure.get("detail")).and_then(Value::as_str).ok_or_else(|| io::Error::other("the refusal must retain its native parent"))?;
                    let expected_prefix = format!("the directory {}/rust-test-isolator-", parent.display());
                    let token = detail.strip_prefix(&expected_prefix).and_then(|rest| rest.strip_suffix(" is not a usable absolute path")).ok_or_else(|| io::Error::other("the refusal must retain its exact parent and cause"))?;
                    prop_assert_eq!(token.len(), 6);
                    prop_assert!(token.bytes().all(|byte| byte.is_ascii_alphanumeric()));
                    let class = "repository";
                    let stage = "preflight";
                    let expected_detail = format!("{expected_prefix}{token} is not a usable absolute path");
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
                            "detail": expected_detail,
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
                    let expected_report = serde_json::to_string(&expected)?;
                    let stdout = format!("{expected_report}\n").into_bytes();
                    let stderr = format!("rust-test-isolator: invocation failed before planning\nrust-test-isolator: {expected_detail}\n").into_bytes();
                    prop_assert_eq!((output.status.code(), output.stdout, output.stderr), (Some(fixture::REPOSITORY_EXIT), stdout, stderr));
                    prop_assert_eq!(fs::read_dir(&parent)?.count(), 0);
                }
            }
        }
    }
}
