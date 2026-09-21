//! Real-process qualification of a standard binary entrypoint.

#![forbid(unsafe_code)]

use clap as _;
use proc_macro2 as _;
use proptest as _;
use rust_test_isolator as _;
#[cfg(unix)]
use rustix as _;
use serde as _;
use signal_hook as _;
use syn as _;
use tempfile as _;
use toml as _;

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "fixture failures must fail the integration test"
)]
#[expect(
    clippy::inline_modules,
    reason = "the integration test owns this module"
)]
mod tests {
    use fixture_harness::scratch::Repo;
    use fixture_harness::workspace::Workspace;
    use std::fs;
    use std::process::Command;

    #[test]
    fn qualifies_the_real_binary_through_both_process_contracts() {
        let fixture =
            Workspace::materialize_binary_entrypoint().expect("the fixture must materialize");
        let repo = Repo::init().expect("the fixture repository must initialize");
        for relative in ["Cargo.toml", "src/main.rs", "tests/process-contract.rs"] {
            let contents = fs::read_to_string(fixture.path().join(relative))
                .expect("the fixture source must read");
            repo.write_file(relative, &contents)
                .expect("the fixture source must copy");
        }
        repo.write_file(
            "rust-toolchain.toml",
            include_str!("../rust-toolchain.toml"),
        )
        .expect("the toolchain must be pinned");
        repo.commit_all("Add process contract fixture")
            .expect("the source must commit");
        let modes: [(Option<&str>, usize); 3] =
            [(None, 2), (Some("--coverage"), 3), (Some("--mutate"), 3)];
        for (mode, expected_events) in modes {
            let output = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
                .current_dir(repo.path())
                .args(["--function", "main", "--jobs", "2"])
                .args(mode)
                .output()
                .expect("the verifier process must run");
            assert!(
                output.status.success(),
                "{mode:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let events = String::from_utf8(output.stdout).expect("evidence must be UTF-8");
            assert_eq!(events.lines().count(), expected_events);
            for line in events.lines() {
                let event: serde_json::Value =
                    serde_json::from_str(line).expect("each event must be JSON");
                assert_eq!(
                    event
                        .get("schema_version")
                        .and_then(serde_json::Value::as_u64),
                    Some(13)
                );
            }
            assert!(events.contains("\"visibility\":\"binary-entrypoint\""));
            assert!(events.contains("\"prefix\":\"tests::main\""));
            assert!(events.contains("\"prefix\":\"proptests::main\""));
            if mode.is_none() {
                assert!(events.contains("tests::main::accepts_the_named_argument"));
                assert!(events.contains("tests::main::refuses_an_unknown_argument"));
                assert!(events.contains("tests::main::refuses_a_missing_argument"));
                assert!(events.contains("proptests::main::observes_generated_arguments"));
            }
            assert!(events.contains("\"verdict\":\"passed\""));
        }
    }
}
