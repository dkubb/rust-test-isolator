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
#[expect(
    clippy::implicit_return,
    reason = "pure parsing closures use expression tails for readability"
)]
mod tests {
    use fixture_harness::scratch::Repo;
    use fixture_harness::workspace::Workspace;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    #[test]
    #[expect(
        clippy::cognitive_complexity,
        clippy::default_numeric_fallback,
        clippy::too_many_lines,
        reason = "one linear real-process contract keeps action and complete assertions together; process status fixes the zero to i32"
    )]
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
        let head = repo
            .git(&["rev-parse", "HEAD"])
            .expect("the fixture head must resolve");
        let before = repo
            .git(&["status", "--porcelain=v1", "--untracked-files=all"])
            .expect("the initial status must read");

        let output = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
            .current_dir(repo.path())
            .args(["--all-functions", "--jobs", "2"])
            .output()
            .expect("the verifier process must run");

        let expected_status: Option<i32> = Some(0);
        assert_eq!(output.status.code(), expected_status);
        let stdout = String::from_utf8(output.stdout).expect("evidence must be UTF-8");
        let events = stdout
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("valid JSONL"))
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 2);
        let task = events.first().expect("one task event must exist");
        let summary = events.get(1).expect("one summary event must exist");
        assert_eq!(
            task.pointer("/event").and_then(serde_json::Value::as_str),
            Some("task_observation")
        );
        assert_eq!(
            task.pointer("/schema_version")
                .and_then(serde_json::Value::as_u64),
            Some(13)
        );
        assert_eq!(
            task.pointer("/mode").and_then(serde_json::Value::as_str),
            Some("test")
        );
        assert_eq!(
            task.pointer("/state").and_then(serde_json::Value::as_str),
            Some("passed")
        );
        assert_eq!(
            task.pointer("/head").and_then(serde_json::Value::as_str),
            Some(head.trim())
        );
        assert_eq!(
            task.pointer("/selection/kind")
                .and_then(serde_json::Value::as_str),
            Some("all-functions")
        );
        assert!(
            task.pointer("/selection/exclusions")
                .and_then(serde_json::Value::as_array)
                .is_some_and(Vec::is_empty)
        );
        assert_eq!(
            task.pointer("/selection/functions/0/disposition")
                .and_then(serde_json::Value::as_str),
            Some("selected")
        );
        assert_eq!(
            task.pointer("/selection/functions/0/target/visibility")
                .and_then(serde_json::Value::as_str),
            Some("binary-entrypoint")
        );
        assert_eq!(
            task.pointer("/contracts/0/prefix")
                .and_then(serde_json::Value::as_str),
            Some("tests::main")
        );
        assert_eq!(
            task.pointer("/contracts/1/prefix")
                .and_then(serde_json::Value::as_str),
            Some("proptests::main")
        );
        assert_eq!(
            summary
                .pointer("/event")
                .and_then(serde_json::Value::as_str),
            Some("run_summary")
        );
        assert_eq!(
            summary
                .pointer("/task_count")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );
        assert_eq!(
            summary
                .pointer("/tasks/0/state")
                .and_then(serde_json::Value::as_str),
            Some("passed")
        );
        assert_eq!(
            summary
                .pointer("/postflight/state")
                .and_then(serde_json::Value::as_str),
            Some("stable")
        );
        assert_eq!(
            summary
                .pointer("/cleanup/state")
                .and_then(serde_json::Value::as_str),
            Some("removed")
        );
        assert_eq!(
            summary
                .pointer("/termination")
                .and_then(serde_json::Value::as_str),
            Some("completed")
        );
        assert_eq!(
            summary
                .pointer("/verdict")
                .and_then(serde_json::Value::as_str),
            Some("passed")
        );
        assert_eq!(summary.get("selection"), task.get("selection"));
        assert_eq!(summary.get("run_id"), task.get("run_id"));
        assert_eq!(summary.get("checkout"), task.get("checkout"));
        assert_eq!(summary.get("tools"), task.get("tools"));

        let stderr = String::from_utf8(output.stderr).expect("diagnostics must be UTF-8");
        let diagnostics = stderr.lines().collect::<Vec<_>>();
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(
            diagnostics.first().copied(),
            Some(
                "rust-test-isolator: all current production functions resolved to 1 task(s); verdict passed"
            )
        );
        let cleanup_prefix = "rust-test-isolator: invocation-owned artifacts removed from ";
        let cleanup = diagnostics
            .get(1)
            .and_then(|line| line.strip_prefix(cleanup_prefix))
            .expect("the cleanup diagnostic must name its removed root");
        assert!(!Path::new(cleanup).exists());
        let after = repo
            .git(&["status", "--porcelain=v1", "--untracked-files=all"])
            .expect("the final status must read");
        assert_eq!(after, before);
    }
}
