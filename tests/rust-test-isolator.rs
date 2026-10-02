//! Real-process qualification of the Rust Test Isolator binary entrypoint.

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
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "shared fixture and assertion helpers precede the contract modules that compose them"
)]
mod tests {
    use fixture_harness::scratch::Repo;
    use fixture_harness::workspace::Workspace;
    use rust_test_isolator::failure::USAGE_EXIT_CODE;
    use std::fs;
    use std::path::Path;
    use std::process::{Command, Output};

    fn fixture_repository() -> Repo {
        let fixture =
            Workspace::materialize_binary_entrypoint().expect("the fixture must materialize");
        let repo = Repo::init().expect("the fixture repository must initialize");
        let manifest = fs::read_to_string(fixture.path().join("Cargo.toml"))
            .expect("the fixture manifest must read");
        repo.write_file("Cargo.toml", &manifest)
            .expect("the fixture manifest must copy");
        let source = fs::read_to_string(fixture.path().join("src/main.rs"))
            .expect("the fixture source must read");
        repo.write_file("src/main.rs", &source)
            .expect("the fixture source must copy");
        let contracts = fs::read_to_string(fixture.path().join("tests/process-contract.rs"))
            .expect("the fixture contracts must read");
        repo.write_file("tests/process-contract.rs", &contracts)
            .expect("the fixture contracts must copy");
        repo.write_file(
            "rust-toolchain.toml",
            include_str!("../rust-toolchain.toml"),
        )
        .expect("the toolchain must be pinned");
        repo.commit_all("Add process contract fixture")
            .expect("the source must commit");
        repo
    }

    fn parse_run(output: Output) -> (Option<i32>, Vec<serde_json::Value>, Vec<String>) {
        let status = output.status.code();
        let stdout = String::from_utf8(output.stdout).expect("evidence must be UTF-8");
        let events = stdout
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("valid JSONL"))
            .collect::<Vec<_>>();
        let stderr = String::from_utf8(output.stderr).expect("diagnostics must be UTF-8");
        let diagnostics = stderr.lines().map(str::to_owned).collect::<Vec<_>>();
        (status, events, diagnostics)
    }

    mod main {
        use super::*;

        #[test]
        fn covers_default_and_invalid_job_limit_paths() {
            let rti_temporary = tempfile::tempdir().expect("private nested RTI temporary parent");
            let directory =
                tempfile::tempdir().expect("the non-repository fixture directory must exist");
            let default = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
                .env("TMPDIR", rti_temporary.path())
                .current_dir(directory.path())
                .arg("HEAD")
                .output()
                .expect("the default-job process must run");
            let invalid = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
                .env("TMPDIR", rti_temporary.path())
                .current_dir(directory.path())
                .args(["HEAD", "--jobs", "1025"])
                .output()
                .expect("the invalid-job process must run");

            assert!(!default.status.success());
            assert!(
                String::from_utf8(default.stdout)
                    .expect("taskless evidence must be UTF-8")
                    .contains("\"event\":\"invocation_failure\"")
            );
            let expected_usage_status = Some(i32::from(USAGE_EXIT_CODE));
            assert_eq!(invalid.status.code(), expected_usage_status);
            assert_eq!(
                String::from_utf8(invalid.stderr).expect("diagnostics must be UTF-8"),
                "rust-test-isolator: --jobs 1025 is outside the supported range\n"
            );
        }

        #[test]
        #[expect(
            clippy::cognitive_complexity,
            clippy::default_numeric_fallback,
            clippy::disallowed_methods,
            clippy::indexing_slicing,
            clippy::too_many_lines,
            reason = "one linear real-process contract keeps action and complete assertions together; process status fixes the zero to i32"
        )]
        fn qualifies_the_real_binary_through_both_process_contracts() {
            let rti_temporary = tempfile::tempdir().expect("private nested RTI temporary parent");
            let repo = fixture_repository();
            let head = repo
                .git(&["rev-parse", "HEAD"])
                .expect("the fixture head must resolve");
            let before = repo
                .git(&["status", "--porcelain=v1", "--untracked-files=all"])
                .expect("the initial status must read");

            let output = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
                .env("TMPDIR", rti_temporary.path())
                .current_dir(repo.path())
                .env_remove("RUSTUP_TOOLCHAIN")
                .args(["--all-functions", "--jobs", "2"])
                .output()
                .expect("the verifier process must run");

            let expected_status: Option<i32> = Some(0);
            assert_eq!(
                output.status.code(),
                expected_status,
                "nested RTI stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            );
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
            let tasks = summary
                .pointer("/tasks")
                .and_then(serde_json::Value::as_array)
                .expect("the summary must carry tasks");
            assert_eq!(tasks.len(), 1);
            assert_eq!(
                tasks[0].pointer("/task_id"),
                Some(&serde_json::json!("main#test"))
            );
            assert_eq!(
                tasks[0].pointer("/task_kind"),
                Some(&serde_json::json!("test"))
            );
            assert_eq!(
                tasks[0].pointer("/state"),
                Some(&serde_json::json!("passed"))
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
            let selection = task
                .get("selection")
                .expect("the task must carry its selection");
            let run_id = task
                .get("run_id")
                .and_then(serde_json::Value::as_str)
                .expect("the task must carry a run identifier");
            let checkout = task
                .get("checkout")
                .and_then(serde_json::Value::as_str)
                .expect("the task must carry a checkout digest");
            let tools = task
                .get("tools")
                .and_then(serde_json::Value::as_array)
                .expect("the task must carry tool evidence");
            assert!(!run_id.is_empty());
            assert!(!checkout.is_empty());
            assert!(!tools.is_empty());
            assert_eq!(summary.get("selection"), Some(selection));
            assert_eq!(
                summary
                    .pointer("/run_id")
                    .and_then(serde_json::Value::as_str),
                Some(run_id)
            );
            assert_eq!(
                summary
                    .pointer("/checkout")
                    .and_then(serde_json::Value::as_str),
                Some(checkout)
            );
            assert_eq!(summary.get("tools"), task.get("tools"));

            let stderr = String::from_utf8(output.stderr).expect("diagnostics must be UTF-8");
            let diagnostics = stderr.lines().collect::<Vec<_>>();
            assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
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

        #[test]
        #[expect(
            clippy::cognitive_complexity,
            clippy::default_numeric_fallback,
            clippy::disallowed_methods,
            clippy::indexing_slicing,
            clippy::too_many_lines,
            reason = "one linear process contract keeps every exact-selection assertion visible"
        )]
        fn qualifies_one_exact_binary_through_both_process_contracts() {
            let rti_temporary = tempfile::tempdir().expect("private nested RTI temporary parent");
            let repo = fixture_repository();
            let head = repo
                .git(&["rev-parse", "HEAD"])
                .expect("the fixture head must resolve");
            let before = repo
                .git(&["status", "--porcelain=v1", "--untracked-files=all"])
                .expect("the initial status must read");

            let output = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
                .env("TMPDIR", rti_temporary.path())
                .current_dir(repo.path())
                .env_remove("RUSTUP_TOOLCHAIN")
                .args(["--function", "main", "--jobs", "2"])
                .output()
                .expect("the exact verifier process must run");

            let (status, events, diagnostics) = parse_run(output);
            assert_eq!(status, Some(0));
            assert_eq!(events.len(), 2);
            let task = events.first().expect("one task event must exist");
            let summary = events.get(1).expect("one summary event must exist");
            assert_eq!(
                task.pointer("/event"),
                Some(&serde_json::json!("task_observation"))
            );
            assert_eq!(
                task.pointer("/schema_version"),
                Some(&serde_json::json!(13))
            );
            assert_eq!(task.pointer("/mode"), Some(&serde_json::json!("test")));
            assert_eq!(task.pointer("/state"), Some(&serde_json::json!("passed")));
            assert_eq!(task.pointer("/head"), Some(&serde_json::json!(head.trim())));
            assert_eq!(task.pointer("/target"), Some(&serde_json::json!("main")));
            assert_eq!(
                task.pointer("/task_id"),
                Some(&serde_json::json!("main#test"))
            );
            assert_eq!(task.pointer("/task_kind"), Some(&serde_json::json!("test")));
            assert_eq!(
                task.pointer("/target_detail/visibility"),
                Some(&serde_json::json!("binary-entrypoint"))
            );
            assert_eq!(
                task.pointer("/selection/kind"),
                Some(&serde_json::json!("functions"))
            );
            assert_eq!(
                task.pointer("/selection/queries/0/original"),
                Some(&serde_json::json!("main"))
            );
            assert_eq!(
                task.pointer("/selection/queries/0/disposition"),
                Some(&serde_json::json!("selected"))
            );
            assert_eq!(
                task.pointer("/contracts/0/class"),
                Some(&serde_json::json!("unit"))
            );
            assert_eq!(
                task.pointer("/contracts/0/prefix"),
                Some(&serde_json::json!("tests::main"))
            );
            assert_eq!(
                task.pointer("/contracts/0/test_count"),
                Some(&serde_json::json!(3))
            );
            assert_eq!(
                task.pointer("/contracts/1/class"),
                Some(&serde_json::json!("property"))
            );
            assert_eq!(
                task.pointer("/contracts/1/prefix"),
                Some(&serde_json::json!("proptests::main"))
            );
            assert_eq!(
                task.pointer("/contracts/1/test_count"),
                Some(&serde_json::json!(1))
            );
            assert_eq!(
                summary.pointer("/event"),
                Some(&serde_json::json!("run_summary"))
            );
            assert_eq!(
                summary.pointer("/schema_version"),
                Some(&serde_json::json!(13))
            );
            assert_eq!(summary.pointer("/mode"), Some(&serde_json::json!("test")));
            assert_eq!(summary.pointer("/task_count"), Some(&serde_json::json!(1)));
            let tasks = summary
                .pointer("/tasks")
                .and_then(serde_json::Value::as_array)
                .expect("the summary must carry tasks");
            assert_eq!(tasks.len(), 1);
            assert_eq!(
                tasks[0].pointer("/task_id"),
                Some(&serde_json::json!("main#test"))
            );
            assert_eq!(
                tasks[0].pointer("/task_kind"),
                Some(&serde_json::json!("test"))
            );
            assert_eq!(
                tasks[0].pointer("/state"),
                Some(&serde_json::json!("passed"))
            );
            assert_eq!(
                summary.pointer("/postflight/state"),
                Some(&serde_json::json!("stable"))
            );
            assert_eq!(
                summary.pointer("/cleanup/state"),
                Some(&serde_json::json!("removed"))
            );
            assert_eq!(
                summary.pointer("/termination"),
                Some(&serde_json::json!("completed"))
            );
            assert_eq!(
                summary.pointer("/verdict"),
                Some(&serde_json::json!("passed"))
            );
            let selection = task
                .get("selection")
                .expect("the task must carry its selection");
            let run_id = task
                .get("run_id")
                .and_then(serde_json::Value::as_str)
                .expect("the task must carry a run identifier");
            let checkout = task
                .get("checkout")
                .and_then(serde_json::Value::as_str)
                .expect("the task must carry a checkout digest");
            let tools = task
                .get("tools")
                .and_then(serde_json::Value::as_array)
                .expect("the task must carry tool evidence");
            assert!(!run_id.is_empty());
            assert!(!checkout.is_empty());
            assert!(!tools.is_empty());
            assert_eq!(summary.get("selection"), Some(selection));
            assert_eq!(
                summary
                    .pointer("/run_id")
                    .and_then(serde_json::Value::as_str),
                Some(run_id)
            );
            assert_eq!(
                summary
                    .pointer("/checkout")
                    .and_then(serde_json::Value::as_str),
                Some(checkout)
            );
            assert_eq!(summary.get("tools"), task.get("tools"));
            assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
            assert_eq!(
                diagnostics[0],
                "rust-test-isolator: 1 function query(s) resolved to 1 task(s); verdict passed"
            );
            let cleanup = diagnostics[1]
                .strip_prefix("rust-test-isolator: invocation-owned artifacts removed from ")
                .expect("the cleanup diagnostic must name its removed root");
            assert!(!Path::new(cleanup).exists());
            let after = repo
                .git(&["status", "--porcelain=v1", "--untracked-files=all"])
                .expect("the final status must read");
            assert_eq!(after, before);
        }

        #[test]
        #[expect(
            clippy::cognitive_complexity,
            clippy::default_numeric_fallback,
            clippy::disallowed_methods,
            clippy::indexing_slicing,
            clippy::too_many_lines,
            reason = "one linear process contract keeps every coverage event and summary assertion visible"
        )]
        fn qualifies_the_real_binary_under_process_coverage() {
            let rti_temporary = tempfile::tempdir().expect("private nested RTI temporary parent");
            let repo = fixture_repository();
            let before = repo
                .git(&["status", "--porcelain=v1", "--untracked-files=all"])
                .expect("the initial status must read");

            let output = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
                .env("TMPDIR", rti_temporary.path())
                .current_dir(repo.path())
                .env_remove("RUSTUP_TOOLCHAIN")
                .args(["--function", "main", "--coverage", "--jobs", "2"])
                .output()
                .expect("the coverage verifier process must run");

            let (status, events, diagnostics) = parse_run(output);
            assert_eq!(status, Some(0));
            assert_eq!(events.len(), 3);
            let unit = events.first().expect("the unit task event must exist");
            let property = events.get(1).expect("the property task event must exist");
            let summary = events.get(2).expect("the summary event must exist");
            assert_eq!(
                unit.pointer("/event"),
                Some(&serde_json::json!("task_observation"))
            );
            assert_eq!(
                unit.pointer("/schema_version"),
                Some(&serde_json::json!(13))
            );
            assert_eq!(unit.pointer("/mode"), Some(&serde_json::json!("coverage")));
            assert_eq!(unit.pointer("/state"), Some(&serde_json::json!("passed")));
            assert_eq!(unit.pointer("/target"), Some(&serde_json::json!("main")));
            assert_eq!(
                unit.pointer("/task_id"),
                Some(&serde_json::json!("main#coverage-unit"))
            );
            assert_eq!(
                unit.pointer("/task_kind"),
                Some(&serde_json::json!("coverage-unit"))
            );
            assert_eq!(
                unit.pointer("/contracts/0/class"),
                Some(&serde_json::json!("unit"))
            );
            assert_eq!(
                unit.pointer("/contracts/0/prefix"),
                Some(&serde_json::json!("tests::main"))
            );
            assert_eq!(
                unit.pointer("/contracts/0/test_count"),
                Some(&serde_json::json!(3))
            );
            assert_eq!(unit.pointer("/contracts/1"), None);
            assert_eq!(
                unit.pointer("/target_detail/visibility"),
                Some(&serde_json::json!("binary-entrypoint"))
            );
            assert_eq!(
                unit.pointer("/selection/kind"),
                Some(&serde_json::json!("functions"))
            );
            assert_eq!(
                unit.pointer("/selection/queries/0/original"),
                Some(&serde_json::json!("main"))
            );
            assert_eq!(
                unit.pointer("/selection/queries/0/disposition"),
                Some(&serde_json::json!("selected"))
            );
            assert_eq!(
                property.pointer("/event"),
                Some(&serde_json::json!("task_observation"))
            );
            assert_eq!(
                property.pointer("/schema_version"),
                Some(&serde_json::json!(13))
            );
            assert_eq!(
                property.pointer("/mode"),
                Some(&serde_json::json!("coverage"))
            );
            assert_eq!(
                property.pointer("/state"),
                Some(&serde_json::json!("passed"))
            );
            assert_eq!(
                property.pointer("/target"),
                Some(&serde_json::json!("main"))
            );
            assert_eq!(
                property.pointer("/task_id"),
                Some(&serde_json::json!("main#coverage-property"))
            );
            assert_eq!(
                property.pointer("/task_kind"),
                Some(&serde_json::json!("coverage-property"))
            );
            assert_eq!(
                property.pointer("/contracts/0/class"),
                Some(&serde_json::json!("property"))
            );
            assert_eq!(
                property.pointer("/contracts/0/prefix"),
                Some(&serde_json::json!("proptests::main"))
            );
            assert_eq!(
                property.pointer("/contracts/0/test_count"),
                Some(&serde_json::json!(1))
            );
            assert_eq!(property.pointer("/contracts/1"), None);
            assert_eq!(
                property.pointer("/target_detail/visibility"),
                Some(&serde_json::json!("binary-entrypoint"))
            );
            let unit_selection = unit
                .get("selection")
                .expect("the unit task must carry its selection");
            let unit_run_id = unit
                .get("run_id")
                .and_then(serde_json::Value::as_str)
                .expect("the unit task must carry a run identifier");
            let unit_checkout = unit
                .get("checkout")
                .and_then(serde_json::Value::as_str)
                .expect("the unit task must carry a checkout digest");
            let unit_tools = unit
                .get("tools")
                .and_then(serde_json::Value::as_array)
                .expect("the unit task must carry tool evidence");
            assert!(!unit_run_id.is_empty());
            assert!(!unit_checkout.is_empty());
            assert!(!unit_tools.is_empty());
            assert_eq!(property.get("selection"), Some(unit_selection));
            assert_eq!(
                property
                    .pointer("/run_id")
                    .and_then(serde_json::Value::as_str),
                Some(unit_run_id)
            );
            assert_eq!(
                property
                    .pointer("/checkout")
                    .and_then(serde_json::Value::as_str),
                Some(unit_checkout)
            );
            assert_eq!(property.get("tools"), unit.get("tools"));
            assert_eq!(
                summary.pointer("/event"),
                Some(&serde_json::json!("run_summary"))
            );
            assert_eq!(
                summary.pointer("/schema_version"),
                Some(&serde_json::json!(13))
            );
            assert_eq!(
                summary.pointer("/mode"),
                Some(&serde_json::json!("coverage"))
            );
            assert_eq!(summary.pointer("/task_count"), Some(&serde_json::json!(2)));
            let tasks = summary
                .pointer("/tasks")
                .and_then(serde_json::Value::as_array)
                .expect("the summary must carry tasks");
            assert_eq!(tasks.len(), 2);
            assert_eq!(
                tasks[0].pointer("/task_id"),
                Some(&serde_json::json!("main#coverage-unit"))
            );
            assert_eq!(
                tasks[0].pointer("/task_kind"),
                Some(&serde_json::json!("coverage-unit"))
            );
            assert_eq!(
                tasks[0].pointer("/state"),
                Some(&serde_json::json!("passed"))
            );
            assert_eq!(
                tasks[1].pointer("/task_id"),
                Some(&serde_json::json!("main#coverage-property"))
            );
            assert_eq!(
                tasks[1].pointer("/task_kind"),
                Some(&serde_json::json!("coverage-property"))
            );
            assert_eq!(
                tasks[1].pointer("/state"),
                Some(&serde_json::json!("passed"))
            );
            assert_eq!(
                summary.pointer("/postflight/state"),
                Some(&serde_json::json!("stable"))
            );
            assert_eq!(
                summary.pointer("/cleanup/state"),
                Some(&serde_json::json!("removed"))
            );
            assert_eq!(
                summary.pointer("/termination"),
                Some(&serde_json::json!("completed"))
            );
            assert_eq!(
                summary.pointer("/verdict"),
                Some(&serde_json::json!("passed"))
            );
            let selection = unit
                .get("selection")
                .expect("the unit task must carry its selection");
            let run_id = unit
                .get("run_id")
                .and_then(serde_json::Value::as_str)
                .expect("the unit task must carry a run identifier");
            let checkout = unit
                .get("checkout")
                .and_then(serde_json::Value::as_str)
                .expect("the unit task must carry a checkout digest");
            let tools = unit
                .get("tools")
                .and_then(serde_json::Value::as_array)
                .expect("the unit task must carry tool evidence");
            assert!(!run_id.is_empty());
            assert!(!checkout.is_empty());
            assert!(!tools.is_empty());
            assert_eq!(summary.get("selection"), Some(selection));
            assert_eq!(
                summary
                    .pointer("/run_id")
                    .and_then(serde_json::Value::as_str),
                Some(run_id)
            );
            assert_eq!(
                summary
                    .pointer("/checkout")
                    .and_then(serde_json::Value::as_str),
                Some(checkout)
            );
            assert_eq!(summary.get("tools"), unit.get("tools"));
            assert_eq!(diagnostics.len(), 13, "{diagnostics:#?}");
            assert!(diagnostics[0].starts_with("rust-test-isolator: coverage after tree "));
            assert!(diagnostics[0].ends_with(" produced 2 report(s) for 2 task(s)"));
            assert_eq!(
                diagnostics[1],
                "rust-test-isolator: coverage task main#coverage-unit"
            );
            assert!(
                diagnostics[2].starts_with("rust-test-isolator: coverage command cargo llvm-cov ")
            );
            assert!(diagnostics[2].contains("test(=tests::main::accepts_the_named_argument)"));
            assert!(diagnostics[2].contains("test(=tests::main::refuses_a_missing_argument)"));
            assert!(diagnostics[2].contains("test(=tests::main::refuses_an_unknown_argument)"));
            assert!(diagnostics[3].starts_with("rust-test-isolator: coverage report "));
            assert_eq!(
                diagnostics[4],
                "the coverage verdict is a source-level union over 1 generated function; it does not establish an individual verdict for any generated function, monomorphization, or instance"
            );
            assert_eq!(
                diagnostics[5],
                "every enforced coverage item in the target's span executed"
            );
            assert_eq!(
                diagnostics[6],
                "rust-test-isolator: coverage task main#coverage-property"
            );
            assert!(
                diagnostics[7].starts_with("rust-test-isolator: coverage command cargo llvm-cov ")
            );
            assert!(
                diagnostics[7].contains("test(=proptests::main::observes_generated_arguments)")
            );
            assert!(diagnostics[8].starts_with("rust-test-isolator: coverage report "));
            assert_eq!(diagnostics[9], diagnostics[4]);
            assert_eq!(diagnostics[10], diagnostics[5]);
            assert_eq!(
                diagnostics[11],
                "rust-test-isolator: 1 function query(s) resolved to 2 task(s); verdict passed"
            );
            let cleanup = diagnostics[12]
                .strip_prefix("rust-test-isolator: invocation-owned artifacts removed from ")
                .expect("the cleanup diagnostic must name its removed root");
            assert!(diagnostics[2].contains(cleanup));
            assert!(diagnostics[3].contains(cleanup));
            assert!(diagnostics[7].contains(cleanup));
            assert!(diagnostics[8].contains(cleanup));
            assert!(!Path::new(cleanup).exists());
            let after = repo
                .git(&["status", "--porcelain=v1", "--untracked-files=all"])
                .expect("the final status must read");
            assert_eq!(after, before);
        }

        #[test]
        #[expect(
            clippy::cognitive_complexity,
            clippy::default_numeric_fallback,
            clippy::disallowed_methods,
            clippy::indexing_slicing,
            clippy::too_many_lines,
            reason = "one linear process contract keeps every mutation event and summary assertion visible"
        )]
        fn qualifies_the_real_binary_under_process_mutation() {
            let rti_temporary = tempfile::tempdir().expect("private nested RTI temporary parent");
            let repo = fixture_repository();
            let before = repo
                .git(&["status", "--porcelain=v1", "--untracked-files=all"])
                .expect("the initial status must read");

            let output = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
                .env("TMPDIR", rti_temporary.path())
                .current_dir(repo.path())
                .env_remove("RUSTUP_TOOLCHAIN")
                .args(["--function", "main", "--mutate", "--jobs", "2"])
                .output()
                .expect("the mutation verifier process must run");

            let (status, events, diagnostics) = parse_run(output);
            assert_eq!(status, Some(0));
            assert_eq!(events.len(), 3);
            let unit = events.first().expect("the unit task event must exist");
            let property = events.get(1).expect("the property task event must exist");
            let summary = events.get(2).expect("the summary event must exist");
            assert_eq!(
                unit.pointer("/event"),
                Some(&serde_json::json!("task_observation"))
            );
            assert_eq!(
                unit.pointer("/schema_version"),
                Some(&serde_json::json!(13))
            );
            assert_eq!(unit.pointer("/mode"), Some(&serde_json::json!("mutation")));
            assert_eq!(unit.pointer("/state"), Some(&serde_json::json!("passed")));
            assert_eq!(unit.pointer("/target"), Some(&serde_json::json!("main")));
            assert_eq!(
                unit.pointer("/task_id"),
                Some(&serde_json::json!("main#mutation-unit"))
            );
            assert_eq!(
                unit.pointer("/task_kind"),
                Some(&serde_json::json!("mutation-unit"))
            );
            assert_eq!(
                unit.pointer("/contracts/0/class"),
                Some(&serde_json::json!("unit"))
            );
            assert_eq!(
                unit.pointer("/contracts/0/prefix"),
                Some(&serde_json::json!("tests::main"))
            );
            assert_eq!(
                unit.pointer("/contracts/0/test_count"),
                Some(&serde_json::json!(3))
            );
            assert_eq!(unit.pointer("/contracts/1"), None);
            assert_eq!(
                unit.pointer("/target_detail/visibility"),
                Some(&serde_json::json!("binary-entrypoint"))
            );
            assert_eq!(
                unit.pointer("/selection/kind"),
                Some(&serde_json::json!("functions"))
            );
            assert_eq!(
                unit.pointer("/selection/queries/0/original"),
                Some(&serde_json::json!("main"))
            );
            assert_eq!(
                unit.pointer("/selection/queries/0/disposition"),
                Some(&serde_json::json!("selected"))
            );
            assert_eq!(
                property.pointer("/event"),
                Some(&serde_json::json!("task_observation"))
            );
            assert_eq!(
                property.pointer("/schema_version"),
                Some(&serde_json::json!(13))
            );
            assert_eq!(
                property.pointer("/mode"),
                Some(&serde_json::json!("mutation"))
            );
            assert_eq!(
                property.pointer("/state"),
                Some(&serde_json::json!("passed"))
            );
            assert_eq!(
                property.pointer("/target"),
                Some(&serde_json::json!("main"))
            );
            assert_eq!(
                property.pointer("/task_id"),
                Some(&serde_json::json!("main#mutation-property"))
            );
            assert_eq!(
                property.pointer("/task_kind"),
                Some(&serde_json::json!("mutation-property"))
            );
            assert_eq!(
                property.pointer("/contracts/0/class"),
                Some(&serde_json::json!("property"))
            );
            assert_eq!(
                property.pointer("/contracts/0/prefix"),
                Some(&serde_json::json!("proptests::main"))
            );
            assert_eq!(
                property.pointer("/contracts/0/test_count"),
                Some(&serde_json::json!(1))
            );
            assert_eq!(property.pointer("/contracts/1"), None);
            assert_eq!(
                property.pointer("/target_detail/visibility"),
                Some(&serde_json::json!("binary-entrypoint"))
            );
            let unit_selection = unit
                .get("selection")
                .expect("the unit task must carry its selection");
            let unit_run_id = unit
                .get("run_id")
                .and_then(serde_json::Value::as_str)
                .expect("the unit task must carry a run identifier");
            let unit_checkout = unit
                .get("checkout")
                .and_then(serde_json::Value::as_str)
                .expect("the unit task must carry a checkout digest");
            let unit_tools = unit
                .get("tools")
                .and_then(serde_json::Value::as_array)
                .expect("the unit task must carry tool evidence");
            assert!(!unit_run_id.is_empty());
            assert!(!unit_checkout.is_empty());
            assert!(!unit_tools.is_empty());
            assert_eq!(property.get("selection"), Some(unit_selection));
            assert_eq!(
                property
                    .pointer("/run_id")
                    .and_then(serde_json::Value::as_str),
                Some(unit_run_id)
            );
            assert_eq!(
                property
                    .pointer("/checkout")
                    .and_then(serde_json::Value::as_str),
                Some(unit_checkout)
            );
            assert_eq!(property.get("tools"), unit.get("tools"));
            assert_eq!(
                summary.pointer("/event"),
                Some(&serde_json::json!("run_summary"))
            );
            assert_eq!(
                summary.pointer("/schema_version"),
                Some(&serde_json::json!(13))
            );
            assert_eq!(
                summary.pointer("/mode"),
                Some(&serde_json::json!("mutation"))
            );
            assert_eq!(summary.pointer("/task_count"), Some(&serde_json::json!(2)));
            let tasks = summary
                .pointer("/tasks")
                .and_then(serde_json::Value::as_array)
                .expect("the summary must carry tasks");
            assert_eq!(tasks.len(), 2);
            assert_eq!(
                tasks[0].pointer("/task_id"),
                Some(&serde_json::json!("main#mutation-unit"))
            );
            assert_eq!(
                tasks[0].pointer("/task_kind"),
                Some(&serde_json::json!("mutation-unit"))
            );
            assert_eq!(
                tasks[0].pointer("/state"),
                Some(&serde_json::json!("passed"))
            );
            assert_eq!(
                tasks[1].pointer("/task_id"),
                Some(&serde_json::json!("main#mutation-property"))
            );
            assert_eq!(
                tasks[1].pointer("/task_kind"),
                Some(&serde_json::json!("mutation-property"))
            );
            assert_eq!(
                tasks[1].pointer("/state"),
                Some(&serde_json::json!("passed"))
            );
            assert_eq!(
                summary.pointer("/postflight/state"),
                Some(&serde_json::json!("stable"))
            );
            assert_eq!(
                summary.pointer("/cleanup/state"),
                Some(&serde_json::json!("removed"))
            );
            assert_eq!(
                summary.pointer("/termination"),
                Some(&serde_json::json!("completed"))
            );
            assert_eq!(
                summary.pointer("/verdict"),
                Some(&serde_json::json!("passed"))
            );
            let selection = unit
                .get("selection")
                .expect("the unit task must carry its selection");
            let run_id = unit
                .get("run_id")
                .and_then(serde_json::Value::as_str)
                .expect("the unit task must carry a run identifier");
            let checkout = unit
                .get("checkout")
                .and_then(serde_json::Value::as_str)
                .expect("the unit task must carry a checkout digest");
            let tools = unit
                .get("tools")
                .and_then(serde_json::Value::as_array)
                .expect("the unit task must carry tool evidence");
            assert!(!run_id.is_empty());
            assert!(!checkout.is_empty());
            assert!(!tools.is_empty());
            assert_eq!(summary.get("selection"), Some(selection));
            assert_eq!(
                summary
                    .pointer("/run_id")
                    .and_then(serde_json::Value::as_str),
                Some(run_id)
            );
            assert_eq!(
                summary
                    .pointer("/checkout")
                    .and_then(serde_json::Value::as_str),
                Some(checkout)
            );
            assert_eq!(summary.get("tools"), unit.get("tools"));
            assert_eq!(diagnostics.len(), 11, "{diagnostics:#?}");
            assert!(diagnostics[0].starts_with("rust-test-isolator: mutation after tree "));
            assert!(diagnostics[0].ends_with(" produced 2 report(s) for 2 task(s)"));
            assert_eq!(
                diagnostics[1],
                "rust-test-isolator: mutation task main#mutation-unit"
            );
            assert!(
                diagnostics[2].starts_with("rust-test-isolator: mutation command cargo mutants ")
            );
            assert!(diagnostics[2].contains("test(=tests::main::accepts_the_named_argument)"));
            assert!(diagnostics[2].contains("test(=tests::main::refuses_a_missing_argument)"));
            assert!(diagnostics[2].contains("test(=tests::main::refuses_an_unknown_argument)"));
            assert!(diagnostics[3].starts_with("rust-test-isolator: mutation outcomes "));
            assert!(diagnostics[3].contains("/mutants.out/outcomes.json ("));
            assert!(diagnostics[3].ends_with(" bytes)"));
            assert_eq!(
                diagnostics[4],
                "rust-test-isolator: mutation result caught 2, surviving 0, timed-out 0, unaccounted 0, unviable 0"
            );
            assert_eq!(
                diagnostics[5],
                "rust-test-isolator: mutation task main#mutation-property"
            );
            assert!(
                diagnostics[6].starts_with("rust-test-isolator: mutation command cargo mutants ")
            );
            assert!(
                diagnostics[6].contains("test(=proptests::main::observes_generated_arguments)")
            );
            assert!(diagnostics[7].starts_with("rust-test-isolator: mutation outcomes "));
            assert!(diagnostics[7].contains("/mutants.out/outcomes.json ("));
            assert!(diagnostics[7].ends_with(" bytes)"));
            assert_eq!(diagnostics[8], diagnostics[4]);
            assert_eq!(
                diagnostics[9],
                "rust-test-isolator: 1 function query(s) resolved to 2 task(s); verdict passed"
            );
            let cleanup = diagnostics[10]
                .strip_prefix("rust-test-isolator: invocation-owned artifacts removed from ")
                .expect("the cleanup diagnostic must name its removed root");
            assert!(diagnostics[2].contains(cleanup));
            assert!(diagnostics[3].contains(cleanup));
            assert!(diagnostics[6].contains(cleanup));
            assert!(diagnostics[7].contains(cleanup));
            assert!(!Path::new(cleanup).exists());
            let after = repo
                .git(&["status", "--porcelain=v1", "--untracked-files=all"])
                .expect("the final status must read");
            assert_eq!(after, before);
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "fixture failures must fail the integration test"
)]
#[expect(
    clippy::inline_modules,
    reason = "the integration test owns this module"
)]
mod proptests {
    mod main {
        use proptest::prelude::*;
        use std::process::Command;

        const FIRST_UNSUPPORTED_JOB_LIMIT: u16 = 1_025;
        const FIRST_SUPPORTED_JOB_LIMIT: u16 = 1;
        const LAST_SAMPLED_JOB_LIMIT: u16 = 8;
        const USAGE: i32 = 2;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn valid_job_limits_reach_terminal_reporting(
                jobs in FIRST_SUPPORTED_JOB_LIMIT..=LAST_SAMPLED_JOB_LIMIT,
            ) {
                let rti_temporary = tempfile::tempdir().expect("private nested RTI temporary parent");
                let directory = tempfile::tempdir()
                    .expect("the non-repository fixture directory must exist");
                let job_text = jobs.to_string();
                for explicit_jobs in [false, true] {
                    let mut arguments = vec!["HEAD"];
                    if explicit_jobs {
                        arguments.extend(["--jobs", job_text.as_str()]);
                    }
                    let output = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
                        .env("TMPDIR", rti_temporary.path())
                        .current_dir(directory.path())
                        .args(arguments)
                        .output()
                        .expect("the verifier process must run");
                    let stdout = String::from_utf8(output.stdout)
                        .expect("taskless evidence must be UTF-8");
                    let stderr = String::from_utf8(output.stderr)
                        .expect("diagnostics must be UTF-8");

                    prop_assert!(!output.status.success());
                    prop_assert!(stdout.contains("\"event\":\"invocation_failure\""));
                    prop_assert!(stderr.contains("rust-test-isolator:"));
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn refuses_every_job_limit_above_the_supported_range(
                jobs in FIRST_UNSUPPORTED_JOB_LIMIT..=u16::MAX,
            ) {
                let rti_temporary = tempfile::tempdir().expect("private nested RTI temporary parent");
                let output = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
                    .env("TMPDIR", rti_temporary.path())
                    .args(["HEAD", "--jobs", &jobs.to_string()])
                    .output()
                    .expect("the verifier process must run");

                let expected_status = Some(USAGE);
                prop_assert_eq!(output.status.code(), expected_status);
                prop_assert!(output.stdout.is_empty());
                prop_assert_eq!(
                    String::from_utf8(output.stderr).expect("diagnostics must be UTF-8"),
                    format!(
                        "rust-test-isolator: --jobs {jobs} is outside the supported range\n"
                    )
                );
            }
        }
    }
}
