//! Real-process qualification of exhaustive workspace selection.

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
    #[expect(
        clippy::disallowed_methods,
        reason = "serde_json's builder unwraps serialization of infallible primitive fixture values"
    )]
    #[expect(
        clippy::cognitive_complexity,
        clippy::too_many_lines,
        reason = "one process qualification pins every field of its terminal observation"
    )]
    #[expect(
        clippy::default_numeric_fallback,
        reason = "JSON fixture numbers are inferred by serde_json"
    )]
    #[expect(
        clippy::indexing_slicing,
        reason = "the preceding exact length assertions prove every evidence projection index"
    )]
    fn selects_functions_from_a_nondefault_workspace_member() {
        const CONTRACT_REFUSAL: i32 = 6;
        let rti_temporary = tempfile::tempdir().expect("private nested RTI temporary parent");

        let fixture =
            Workspace::materialize_member_workspace().expect("the member fixture must materialize");
        let repo = Repo::init().expect("the member repository must initialize");
        let manifest = fs::read_to_string(fixture.path().join("Cargo.toml"))
            .expect("the root manifest must read");
        repo.write_file("Cargo.toml", &manifest)
            .expect("the root manifest must copy");
        let source = fs::read_to_string(fixture.path().join("src/main.rs"))
            .expect("the root source must read");
        repo.write_file("src/main.rs", &source)
            .expect("the root source must copy");
        let member_manifest = fs::read_to_string(fixture.path().join("member/Cargo.toml"))
            .expect("the member manifest must read");
        repo.write_file("member/Cargo.toml", &member_manifest)
            .expect("the member manifest must copy");
        let member_source = fs::read_to_string(fixture.path().join("member/src/lib.rs"))
            .expect("the member source must read");
        repo.write_file("member/src/lib.rs", &member_source)
            .expect("the member source must copy");
        repo.write_file(
            "rust-toolchain.toml",
            include_str!("../rust-toolchain.toml"),
        )
        .expect("the toolchain must be pinned");
        repo.commit_all("Add nondefault member fixture")
            .expect("the member fixture must commit");
        let before = repo
            .git(&["status", "--porcelain=v1", "--untracked-files=all"])
            .expect("the initial status must read");

        let output = Command::new(env!("CARGO_BIN_EXE_rust-test-isolator"))
            .env("TMPDIR", rti_temporary.path())
            .current_dir(repo.path())
            .args(["--all-functions", "--jobs", "2"])
            .output()
            .expect("the verifier process must run");

        let expected_status = Some(CONTRACT_REFUSAL);
        assert_eq!(output.status.code(), expected_status);
        let stdout = String::from_utf8(output.stdout).expect("evidence must be UTF-8");
        assert_eq!(stdout.lines().count(), 1);
        let event: serde_json::Value =
            serde_json::from_str(&stdout).expect("the refusal evidence must be valid JSON");
        assert_eq!(
            event.pointer("/event"),
            Some(&serde_json::json!("invocation_failure"))
        );
        assert_eq!(
            event.pointer("/schema_version"),
            Some(&serde_json::json!(13))
        );
        assert_eq!(event.pointer("/mode"), Some(&serde_json::json!("test")));
        assert_eq!(event.pointer("/jobs"), Some(&serde_json::json!(2)));
        assert_eq!(event.pointer("/fail_fast"), Some(&serde_json::json!(false)));
        assert_eq!(event.pointer("/verbose"), Some(&serde_json::json!(false)));
        assert_eq!(
            event.pointer("/phase"),
            Some(&serde_json::json!("pre_plan"))
        );
        assert_eq!(
            event.pointer("/termination"),
            Some(&serde_json::json!("failed"))
        );
        assert_eq!(
            event.pointer("/selection"),
            Some(&serde_json::json!({ "kind": "all-functions" }))
        );
        assert_eq!(
            event.pointer("/retained_artifacts"),
            Some(&serde_json::json!([]))
        );
        assert_eq!(
            event.pointer("/failure/stage"),
            Some(&serde_json::json!("contract_mapping"))
        );
        assert_eq!(
            event.pointer("/failure/class"),
            Some(&serde_json::json!("contract"))
        );
        assert_eq!(
            event.pointer("/failure/cause"),
            Some(&serde_json::json!("open"))
        );
        assert_eq!(
            event.pointer("/failure/kind"),
            Some(&serde_json::json!("child_refusal"))
        );
        let detail = "2 target(s) have no usable contract:\n  Store::values: Store::values has no unit contract: no test lies below tests::store::values (add at least one test below the reported contract prefix)\n  main: main has no unit contract: no test lies below tests::main (add at least one test below the reported contract prefix)";
        assert_eq!(
            event.pointer("/failure/detail"),
            Some(&serde_json::json!(detail))
        );

        let children = event
            .pointer("/failure/children")
            .and_then(serde_json::Value::as_array)
            .expect("the refusal must retain its child evidence");
        assert_eq!(children.len(), 1);
        let child = &children[0];
        assert_eq!(
            child.pointer("/request/program"),
            Some(&serde_json::json!("cargo"))
        );
        assert_eq!(
            child.pointer("/request/stdout_capture"),
            Some(&serde_json::json!("structured"))
        );
        assert_eq!(
            child.pointer("/child/completion/kind"),
            Some(&serde_json::json!("succeeded"))
        );
        assert_eq!(
            child.pointer("/child/stdout/truncated"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            child.pointer("/child/stderr/truncated"),
            Some(&serde_json::json!(false))
        );

        let arguments = child
            .pointer("/request/arguments")
            .and_then(serde_json::Value::as_array)
            .expect("the inventory request must retain its arguments");
        assert_eq!(arguments.len(), 18);
        let expected_prefix = serde_json::json!([
            "nextest",
            "list",
            "--message-format",
            "json",
            "--ignore-default-filter",
            "--config-file"
        ]);
        assert_eq!(
            &arguments[0..6],
            expected_prefix
                .as_array()
                .expect("the expected prefix must be an array")
        );
        let config = arguments[6]
            .as_str()
            .expect("the config path must be a string");
        assert!(config.ends_with("/rust-test-isolator-nextest.toml"));
        assert_eq!(arguments[7], serde_json::json!("--target-dir"));
        let target_dir = arguments[8]
            .as_str()
            .expect("the target directory must be a string");
        assert!(target_dir.ends_with("/inventory"));
        let target = arguments[10]
            .as_str()
            .expect("the target triple must be a string");
        assert!(!target.is_empty());
        let expected_suffix =
            serde_json::json!(["--target", target, "--cargo-profile", "test", "--locked"]);
        assert_eq!(
            &arguments[9..14],
            expected_suffix
                .as_array()
                .expect("the expected suffix must be an array")
        );
        let expected_packages =
            serde_json::json!(["--package", "member", "--package", "workspace-root"]);
        assert_eq!(
            &arguments[14..],
            expected_packages
                .as_array()
                .expect("the selected packages must be an array")
        );
        let config_root = config
            .strip_suffix("/rust-test-isolator-nextest.toml")
            .expect("the config suffix must have matched");
        let target_root = target_dir
            .strip_suffix("/inventory")
            .expect("the target suffix must have matched");
        assert_eq!(config_root, target_root);

        let inventory_output = child
            .pointer("/child/stdout/retained")
            .and_then(serde_json::Value::as_str)
            .expect("the inventory output must be retained");
        let inventory: serde_json::Value =
            serde_json::from_str(inventory_output).expect("the inventory must be valid JSON");
        assert_eq!(
            inventory.pointer("/rust-build-meta/target-platform"),
            Some(&serde_json::json!(target))
        );
        let inventory_text = inventory.to_string();
        assert!(inventory_text.contains("\"package-name\":\"member\""));
        assert!(inventory_text.contains("\"kind\":\"lib\""));
        assert!(inventory_text.contains("tests::values::enumerates_every_stored_value"));
        assert!(inventory_text.contains("tests::witness::returns_one"));

        let stderr = String::from_utf8(output.stderr).expect("diagnostics must be UTF-8");
        let diagnostics = stderr.lines().collect::<Vec<_>>();
        assert_eq!(
            diagnostics,
            [
                "rust-test-isolator: invocation failed before planning",
                "rust-test-isolator: 2 target(s) have no usable contract:",
                "  Store::values: Store::values has no unit contract: no test lies below tests::store::values (add at least one test below the reported contract prefix)",
                "  main: main has no unit contract: no test lies below tests::main (add at least one test below the reported contract prefix)",
            ]
        );
        let after = repo
            .git(&["status", "--porcelain=v1", "--untracked-files=all"])
            .expect("the final status must read");
        assert_eq!(after, before);
    }
}
