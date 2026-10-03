//! Exercises private-root refusals through the Cargo-built public executable.
#![expect(
    clippy::inline_modules,
    reason = "the process contracts retain the production module and public function namespaces"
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
        pub(super) const SELECTOR_EXIT: i32 = 4;
        pub(super) const SELECTOR: &str = "Git selector is unusable: selector \"HEAD...\" is unsupported: three-dot ranges are outside the initial selector language";
    }

    mod proptests {
        mod run_cancellable {
            use crate::pipeline::fixture;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;
            use serde_json::json;
            use std::fs;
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
        }
    }
}
