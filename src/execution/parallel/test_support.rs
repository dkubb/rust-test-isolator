//! Fixtures and end-to-end soundness regression suites for parallel mutation execution.

#![expect(
    clippy::expect_used,
    reason = "controlled fixture setup and test assertions must succeed"
)]

use super::{
    BaselineRunner, Campaign, CancelOnDrop, Challenge, ExecutionError, ExitCode, Journal,
    LocalPackages, NonZeroUsize, OsString, PLAN_FILE, ParallelFallbackReason, Path, PathBuf,
    RawParallelPlan, Schedule, Value, WorkerChildGuard, baseline_timeout, collect_excluded_paths,
    collect_local_packages, compatibility_fallback, copy_tree_recursive, copy_workspace,
    merge_worker_reports, parallel_coordinator, parallel_coordinator_with, parse_worker_results,
    partition_shards, remove_existing_path, seed_target_dir, snapshot_worker_tree,
};
use crate::checkout::{GitTreeId, LifecyclePhase};
use crate::discovery::test_support::challenge;
use crate::execution::{Observation, OracleRequest, oracle_with};
use crate::mutation::{Candidate, MutantId, MutationCampaign};
use crate::selection::TestPrefix;
use crate::test_support::write_test_executable;
use crate::workspace::{PackageName, SourcePath, TargetKind, TargetName};
use crate::{CheckEvidence, EditSpan, PropertyOutcome, SourceSubstitution, UnitOutcome};
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use proptest::test_runner::Config;
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Command, ExitStatus, Output};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

/// Configure bounded proptest case counts for subprocess-heavy coordinator tests.
pub(super) fn cases(count: u32) -> Config {
    Config::with_cases(count)
}

/// Build a tiny Git-initialized workspace fixture with nested target, `src/target`, and symlinks.
fn fixture_workspace(dir: &Path) -> (PathBuf, GitTreeId) {
    let root = dir.join("workspace");
    fs::create_dir_all(root.join("src/target")).expect("src/target");
    fs::create_dir_all(root.join("nested/target/debug")).expect("nested/target");
    fs::create_dir_all(root.join("target/debug/deps")).expect("target/debug/deps");
    fs::create_dir_all(root.join("target/debug/incremental")).expect("target/debug/incremental");
    fs::create_dir_all(root.join("target/debug/examples")).expect("target/debug/examples");
    fs::create_dir_all(root.join("target/aarch64-apple-darwin/debug/deps")).expect("triple deps");
    fs::create_dir_all(root.join("target/aarch64-apple-darwin/debug/incremental"))
        .expect("triple incremental");
    fs::create_dir_all(root.join("target/rti")).expect("target/rti");
    fs::create_dir_all(root.join("target/verus-mutants")).expect("target/verus-mutants");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("Cargo.toml");
    fs::write(root.join("src/lib.rs"), "a>b").expect("src/lib.rs");
    fs::write(root.join("src/unrelated.txt"), "clean").expect("src/unrelated.txt");
    fs::write(root.join("src/target/mod.rs"), "pub fn keep() {}").expect("src/target/mod.rs");
    fs::write(root.join("nested/Cargo.toml"), "[package]\nname=\"n\"\n").expect("nested Cargo");
    fs::write(root.join("nested/target/debug/skip"), "skip").expect("nested skip");
    fs::write(root.join("target/debug/deps/libdep.rlib"), "warm").expect("warm dep");
    fs::write(root.join("target/debug/incremental/inc"), "inc").expect("inc");
    fs::write(root.join("target/debug/examples/ex"), "ex").expect("ex");
    fs::write(
        root.join("target/aarch64-apple-darwin/debug/deps/libcross.rlib"),
        "cross",
    )
    .expect("cross dep");
    fs::write(
        root.join("target/aarch64-apple-darwin/debug/incremental/inc"),
        "inc",
    )
    .expect("triple inc");
    fs::write(root.join("target/rti/old"), "old").expect("rti old");
    fs::write(root.join("target/verus-mutants/old"), "old").expect("vm old");
    write_test_executable(&root.join("src/helper.sh"), "#!/bin/sh\necho ok\n")
        .expect("executable helper script");
    symlink("src/lib.rs", root.join("link_lib.rs")).expect("relative symlink");
    // Safe relative symlink inside target/ must survive seeding when plan.target is not in target_excluded.
    symlink("libdep.rlib", root.join("target/debug/deps/safe-rel-link"))
        .expect("safe relative target symlink");
    // Outside file linked from inside target/ must be omitted as an escaping symlink.
    let escape_file = dir.join("outside-secret.txt");
    fs::write(&escape_file, "secret").expect("escape file");
    symlink(&escape_file, root.join("target/debug/deps/escape-link")).expect("escape symlink");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["add", "Cargo.toml", "src/lib.rs", "src/unrelated.txt"],
        &["commit", "-q", "-m", "init"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .expect("git")
                .success()
        );
    }
    let tree_out = Command::new("git")
        .current_dir(&root)
        .args(["rev-parse", "HEAD:"])
        .output()
        .expect("git tree");
    assert!(tree_out.status.success());
    let tree = GitTreeId::try_new(
        String::from_utf8(tree_out.stdout)
            .expect("utf8 tree")
            .trim()
            .to_owned(),
    )
    .expect("valid tree id");
    (root.canonicalize().expect("canonical root"), tree)
}

/// Write a tiny shell script implementing the `VERUS_MUTANTS_LIFECYCLE` Unix socket protocol.
fn write_lifecycle_script(path: &Path) {
    let script = concat!(
        "#!/bin/sh\nset -eu\n",
        "python3 -c 'import json, os, socket, sys; ",
        "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); ",
        "s.connect(os.environ[\"RTI_LIFECYCLE_SOCKET\"]); ",
        "s.sendall(json.dumps([sys.argv[1], sys.argv[2]]).encode()); ",
        "s.shutdown(socket.SHUT_WR); ",
        "reply = s.recv(65536).decode(); ",
        "sys.exit(0 if reply == \"ok\" else 1)' \"$1\" \"$2\"\n",
    );
    write_test_executable(path, script).expect("write lifecycle script");
}

/// Write a fake Cargo + libtest pair that satisfies baseline test execution cleanly.
fn write_fake_cargo_and_libtest(dir: &Path, root: &Path) -> PathBuf {
    let fake_bin = dir.join("fake-libtest");
    write_test_executable(
        &fake_bin,
        concat!(
            "#!/bin/sh\n",
            "case \"$*\" in\n",
            "  *--list*)\n",
            "    printf 'tests::edge::one: test\\nproptests::edge::one: test\\n'\n",
            "    ;;\n",
            "  *)\n",
            "    printf 'test %s ... ok\\n\\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\\n' \"$2\"\n",
            "    ;;\n",
            "esac\n",
        ),
    )
    .expect("write fake libtest");
    let dep = fake_bin.with_added_extension("d");
    fs::write(
        &dep,
        format!("{}: {}/src/lib.rs\n", fake_bin.display(), root.display()),
    )
    .expect("write depfile");
    let artifact = json!({
        "reason": "compiler-artifact",
        "package_id": "demo 0.1.0",
        "manifest_path": root.join("Cargo.toml"),
        "target": {"name": "demo", "kind": ["lib"]},
        "profile": {"test": true},
        "fresh": false,
        "executable": fake_bin,
    });
    let finished = json!({"reason": "build-finished", "success": true});
    let fake_cargo = dir.join("fake-cargo");
    write_test_executable(
        &fake_cargo,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"metadata\" ]; then\n  printf '{{\"packages\":[]}}\\n'\n  exit 0\nfi\nprintf '%s\\n%s\\n' '{artifact}' '{finished}'\n",
        ),
    )
    .expect("write fake cargo");
    fake_cargo
}

/// Behavior mode for the fake `cargo-verus-mutants` runner used in unit tests.
#[derive(Clone, Copy)]
enum FakeRunnerMode {
    /// Emit `killed-by-proof` for every mutant and exit 0.
    AllProof,
    /// Emit `survived` for every mutant and exit 1, writing a worker-local log file.
    AllSurvivedWithLog,
    /// Emit `killed-by-proof` for the first mutant in the shard and `survived` for the rest (exit 1).
    Mixed,
    /// Send an out-of-order `applied` before `prepare`.
    BadLifecycle,
    /// Modify an unrelated file during mutant 1 before restoring so contamination check triggers.
    ContaminateTree,
    /// Clear the executable bit on an unchanged file so permission contamination triggers.
    ContaminateChmod,
    /// Create an empty marker directory so directory contamination triggers.
    ContaminateEmptyDir,
    /// Emit exit 0 while reporting `survived` (testing `RunnerExitDisagrees`).
    ExitMismatch,
    /// Emit exit 2 while reporting `survived` (testing exact exit code enforcement).
    ExitCodeTwo,
    /// Report an unlisted mutant ID (testing shard membership rejection).
    WrongShardId,
    /// Delay worker 0 while failing worker 1 with a malformed report.
    DelayedWorkerZeroFailOne,
}

/// Embedded Python driver shared by the fake `cargo-verus-mutants` runner fixtures.
const FAKE_RUNNER_PYTHON: &str = concat!(
    "import json, os, pathlib, socket, subprocess, sys, tempfile, time\n",
    "catalog = json.loads(pathlib.Path(sys.argv[1]).read_text())\n",
    "mode = sys.argv[2]\n",
    "expected_threads = sys.argv[3]\n",
    "assert os.environ.get(\"RTI_VERUS_THREADS\") == expected_threads\n",
    "assert os.environ.get(\"CARGO_BUILD_JOBS\") == expected_threads\n",
    "target_dir = pathlib.Path(os.environ[\"CARGO_TARGET_DIR\"])\n",
    "assert (target_dir / \"debug\" / \"deps\" / \"libdep.rlib\").is_file()\n",
    "assert (target_dir / \"debug\" / \"deps\" / \"safe-rel-link\").is_symlink()\n",
    "assert not (target_dir / \"debug\" / \"deps\" / \"escape-link\").exists()\n",
    "assert not (target_dir / \"debug\" / \"incremental\").exists()\n",
    "assert not (target_dir / \"debug\" / \"examples\").exists()\n",
    "assert (target_dir / \"aarch64-apple-darwin\" / \"debug\" / \"deps\" / \"libcross.rlib\").is_file()\n",
    "assert not (target_dir / \"aarch64-apple-darwin\" / \"debug\" / \"incremental\").exists()\n",
    "assert not (target_dir / \"rti\").exists()\n",
    "assert not (target_dir / \"verus-mutants\").exists()\n",
    "cwd = pathlib.Path.cwd()\n",
    "tmpdir = pathlib.Path(os.environ[\"TMPDIR\"])\n",
    "assert tmpdir.name.startswith(\"rti-t-\"), f\"unexpected TMPDIR: {tmpdir}\"\n",
    "assert tmpdir.parent in (pathlib.Path(\"/tmp\"), pathlib.Path(\"/private/tmp\"))\n",
    "assert len(str(tmpdir)) <= 32, f\"TMPDIR too long for SUN_LEN: {tmpdir}\"\n",
    "(pathlib.Path(os.environ[\"RTI_RUN_DIR\"]) / f\"seen-tmpdir-{cwd.parent.name}\").write_text(str(tmpdir))\n",
    "with tempfile.TemporaryDirectory() as sock_td:\n",
    "    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n",
    "    try:\n",
    "        sock.bind(str(pathlib.Path(sock_td) / \"server.sock\"))\n",
    "    finally:\n",
    "        sock.close()\n",
    "worker_campaign = json.loads((cwd.parent / \"run\" / \"campaign.json\").read_text())\n",
    "assert worker_campaign[\"root\"] == str(cwd.resolve())\n",
    "assert str(target_dir) == str(target_dir.resolve())\n",
    "assert (cwd / \"src\" / \"target\" / \"mod.rs\").is_file()\n",
    "assert not (cwd / \".git\").exists()\n",
    "assert not (cwd / \"nested\" / \"target\").exists()\n",
    "assert (cwd / \"link_lib.rs\").is_symlink()\n",
    "if mode == \"delay0-fail1\" and cwd.parent.name == \"worker-0\":\n",
    "    time.sleep(5)\n",
    "    sys.exit(0)\n",
    "mutants = [a.split(\"=\", 1)[1] for a in sys.argv[4:] if a.startswith(\"--mutant=\")]\n",
    "hook = os.environ[\"VERUS_MUTANTS_LIFECYCLE\"]\n",
    "results = []\n",
    "for idx, mid in enumerate(reversed(mutants)):\n",
    "    cand = catalog[mid]\n",
    "    src_file = cwd / cand[\"file\"]\n",
    "    orig = src_file.read_bytes()\n",
    "    s, e = cand[\"start\"], cand[\"end\"]\n",
    "    mutated = orig[:s] + cand[\"replacement\"].encode() + orig[e:]\n",
    "    if mode == \"bad-lifecycle\":\n",
    "        err_log_dir = cwd / \"target\" / \"verus-mutants\" / \"logs\"\n",
    "        err_log_dir.mkdir(parents=True, exist_ok=True)\n",
    "        (err_log_dir / \"baseline-err.log\").write_text(\"worker failure trace\")\n",
    "        subprocess.run([hook, \"applied\", mid], check=True)\n",
    "    subprocess.run([hook, \"prepare\", mid], check=True)\n",
    "    src_file.write_bytes(mutated)\n",
    "    subprocess.run([hook, \"applied\", mid], check=True)\n",
    "    if mode == \"contaminate\" and idx == 0:\n",
    "        (cwd / \"src\" / \"unrelated.txt\").write_text(\"dirty\")\n",
    "    if mode == \"contaminate-chmod\" and idx == 0:\n",
    "        os.chmod(cwd / \"src\" / \"helper.sh\", 0o644)\n",
    "    if mode == \"contaminate-dir\" and idx == 0:\n",
    "        (cwd / \"src\" / \"empty_marker_dir\").mkdir()\n",
    "    subprocess.run([hook, \"restoring\", mid], check=True)\n",
    "    src_file.write_bytes(orig)\n",
    "    subprocess.run([hook, \"restored\", mid], check=True)\n",
    "    out_kind = \"killed-by-proof\" if (mode == \"all-proof\" or (mode == \"mixed\" and idx == 0)) else \"survived\"\n",
    "    reported = dict(cand)\n",
    "    if mode == \"wrong-shard\":\n",
    "        reported[\"id\"] = \"unlisted-mutant\"\n",
    "    row = {\"mutant\": reported, \"outcome\": out_kind}\n",
    "    if out_kind == \"killed-by-proof\":\n",
    "        row[\"kill\"] = {\"kind\": \"postcondition\", \"line\": 1}\n",
    "    if mode == \"all-survived-log\":\n",
    "        log_dir = cwd / \"target\" / \"verus-mutants\" / \"logs\"\n",
    "        log_dir.mkdir(parents=True, exist_ok=True)\n",
    "        log_path = log_dir / f\"{mid}.log\"\n",
    "        log_path.write_text(f\"log for {mid}\")\n",
    "        row[\"log\"] = f\"target/verus-mutants/logs/{mid}.log\"\n",
    "    results.append(row)\n",
    "if mode == \"delay0-fail1\":\n",
    "    sys.stdout.write(\"not-json\")\n",
    "    sys.exit(1)\n",
    "print(json.dumps({\"schema_version\": 1, \"results\": results}))\n",
    "if mode == \"exit-mismatch\":\n",
    "    sys.exit(0)\n",
    "if mode == \"exit-two\":\n",
    "    sys.exit(2)\n",
    "all_proof = all(r[\"outcome\"] == \"killed-by-proof\" for r in results)\n",
    "sys.exit(0 if all_proof else 1)\n",
);

/// Write a fake `cargo-verus-mutants` script exercising lifecycle, isolation, logs, and errors.
fn write_fake_runner(
    path: &Path,
    selected: &[Challenge],
    mode: FakeRunnerMode,
    expected_threads: usize,
) {
    let catalog: BTreeMap<String, Value> = selected
        .iter()
        .map(|item| {
            (
                item.candidate.id.as_inner().clone(),
                serde_json::to_value(&item.candidate).expect("serialize candidate"),
            )
        })
        .collect();
    let catalog_path = path.with_added_extension("catalog.json");
    fs::write(
        &catalog_path,
        serde_json::to_vec(&catalog).expect("catalog json"),
    )
    .expect("write catalog");
    let mode_tag = match mode {
        FakeRunnerMode::AllProof => "all-proof",
        FakeRunnerMode::AllSurvivedWithLog => "all-survived-log",
        FakeRunnerMode::Mixed => "mixed",
        FakeRunnerMode::BadLifecycle => "bad-lifecycle",
        FakeRunnerMode::ContaminateTree => "contaminate",
        FakeRunnerMode::ContaminateChmod => "contaminate-chmod",
        FakeRunnerMode::ContaminateEmptyDir => "contaminate-dir",
        FakeRunnerMode::ExitMismatch => "exit-mismatch",
        FakeRunnerMode::ExitCodeTwo => "exit-two",
        FakeRunnerMode::WrongShardId => "wrong-shard",
        FakeRunnerMode::DelayedWorkerZeroFailOne => "delay0-fail1",
    };
    let script = format!(
        "#!/bin/sh\nset -eu\npython3 -c '{FAKE_RUNNER_PYTHON}' '{}' '{mode_tag}' '{expected_threads}' \"$@\"\n",
        catalog_path.display(),
    );
    write_test_executable(path, &script).expect("write fake runner");
}

/// Write a campaign + valid plan file into `run_dir` and return `(verus_threads, workers)`.
fn seed_run_dir(
    run_dir: &Path,
    root: &Path,
    tree: &GitTreeId,
    selected: &[Challenge],
    jobs: usize,
) -> (NonZeroUsize, NonZeroUsize) {
    fs::create_dir_all(run_dir).expect("run dir");
    let _journal = Journal::create(run_dir, tree).expect("journal");
    let jobs_nz = NonZeroUsize::new(jobs).expect("positive jobs");
    let budget = match Schedule::from_jobs(Some(jobs_nz), selected.len()) {
        Schedule::Parallel(budget) => Some(budget),
        Schedule::Serial {
            verus_threads: _threads,
        } => None,
    }
    .expect("fixture selects parallel schedule");
    let campaign = Campaign {
        root: root.to_path_buf(),
        tree: tree.clone(),
        output: run_dir.to_path_buf(),
        selected: selected.to_vec(),
    };
    fs::write(
        run_dir.join("campaign.json"),
        serde_json::to_vec(&campaign).expect("campaign json"),
    )
    .expect("write campaign");
    let plan = RawParallelPlan {
        jobs: budget.jobs(),
        target: root.join("target"),
        verus_threads: budget.verus_threads(),
        workers: budget.workers(),
    };
    fs::write(
        run_dir.join(PLAN_FILE),
        serde_json::to_vec(&plan).expect("plan json"),
    )
    .expect("write plan");
    (budget.verus_threads(), budget.workers())
}

/// Exercise proof-killed, survived-with-preserved-logs, and mixed-outcome coordinator runs.
pub(super) fn coordinator_scenarios() {
    let ids = vec![
        String::from("m-z"),
        String::from("m-a"),
        String::from("m-m"),
        String::from("m-b"),
    ];
    coordinator_scenario(&ids, 4, false);
    coordinator_scenario(&ids, 2, true);
    // Mixed outcome batch (one killed-by-proof, others survived) must return FAILURE (kills .all -> .any).
    let dir = tempfile::tempdir().expect("mixed dir");
    let (root, tree) = fixture_workspace(dir.path());
    let selected: Vec<Challenge> = ids
        .iter()
        .map(|id| {
            let mut item = challenge(id);
            item.candidate.id = MutantId::try_new(id.clone()).expect("valid id");
            item
        })
        .collect();
    let run_dir = dir.path().join("run-mixed");
    let (threads, _) = seed_run_dir(&run_dir, &root, &tree, &selected, 2);
    let cargo = write_fake_cargo_and_libtest(dir.path(), &root);
    let lifecycle = dir.path().join("lifecycle");
    write_lifecycle_script(&lifecycle);
    let runner_path = dir.path().join("mixed-runner");
    write_fake_runner(
        &runner_path,
        &selected,
        FakeRunnerMode::Mixed,
        threads.get(),
    );
    let runner_override = OsString::from(&runner_path);
    let baseline = BaselineRunner::InProcess {
        cargo: &cargo,
        verifier: Path::new("cargo-verus"),
    };
    let mut out = Vec::new();
    let code = parallel_coordinator_with(
        &run_dir,
        &cargo,
        &baseline,
        Some(&runner_override),
        &lifecycle,
        &AtomicBool::new(false),
        &mut out,
    )
    .expect("mixed batch succeeds");
    assert_eq!(code, ExitCode::FAILURE);
}

/// Exercise end-to-end parallel execution, isolation, deterministic merging, and preserved logs.
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end coordinator scenario verifies report, preserved prefixed logs, and journal"
)]
pub(super) fn coordinator_scenario(ids: &[String], jobs: usize, proof_killed: bool) {
    let dir = tempfile::tempdir().expect("fixture dir");
    let (root, tree) = fixture_workspace(dir.path());
    let selected: Vec<Challenge> = ids
        .iter()
        .map(|id| {
            let mut item = challenge(id);
            item.candidate.id = MutantId::try_new(id.clone()).expect("valid mutant id");
            item
        })
        .collect();
    let run_dir = dir.path().join("run-001");
    let (verus_threads, workers) = seed_run_dir(&run_dir, &root, &tree, &selected, jobs);
    let shards = partition_shards(&selected, workers);
    assert_eq!(shards.len(), workers.get());
    assert!(shards.iter().all(|shard| !shard.is_empty()));
    let cargo = write_fake_cargo_and_libtest(dir.path(), &root);
    let lifecycle = dir.path().join("lifecycle-hook");
    write_lifecycle_script(&lifecycle);
    let runner_path = dir.path().join("fake-runner");
    let mode = if proof_killed {
        FakeRunnerMode::AllProof
    } else {
        FakeRunnerMode::AllSurvivedWithLog
    };
    write_fake_runner(&runner_path, &selected, mode, verus_threads.get());
    let runner_override = OsString::from(&runner_path);
    let baseline = BaselineRunner::InProcess {
        cargo: &cargo,
        verifier: Path::new("cargo-verus"),
    };
    let mut out = Vec::new();
    let code = parallel_coordinator_with(
        &run_dir,
        &cargo,
        &baseline,
        Some(&runner_override),
        &lifecycle,
        &AtomicBool::new(false),
        &mut out,
    )
    .expect("parallel coordinator succeeds");
    assert_eq!(
        code,
        if proof_killed {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    );
    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs")).expect("live source"),
        "a>b"
    );
    let report: Value = serde_json::from_slice(&out).expect("parse merged JSON");
    assert_eq!(
        report.get("schema_version").and_then(Value::as_u64),
        Some(super::REPORT_VERSION)
    );
    let results = report
        .get("results")
        .and_then(Value::as_array)
        .expect("results array");
    let reported_ids: Vec<&str> = results
        .iter()
        .map(|row| {
            row.pointer("/mutant/id")
                .and_then(Value::as_str)
                .expect("mutant id")
        })
        .collect();
    let mut expected_ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    expected_ids.sort_unstable();
    assert_eq!(reported_ids, expected_ids);
    if !proof_killed {
        for row in results {
            let mid = row
                .pointer("/mutant/id")
                .and_then(Value::as_str)
                .expect("mutant id");
            let log_path = Path::new(
                row.get("log")
                    .and_then(Value::as_str)
                    .expect("preserved log"),
            );
            assert!(
                log_path.starts_with(run_dir.join("worker-logs")) && log_path.is_file(),
                "worker log must be preserved under campaign output: {}",
                log_path.display()
            );
            assert!(
                log_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&format!("{mid}-"))),
                "preserved mutant log must be prefixed with mutant ID: {}",
                log_path.display()
            );
        }
    }
    let events = fs::read_to_string(run_dir.join("events.jsonl")).expect("events");
    for id in &expected_ids {
        assert!(
            events.contains(&format!("\"kind\":\"restored\",\"mutant\":\"{id}\"")),
            "missing restored journal entry for {id}"
        );
    }
    for worker_idx in 0..workers.get() {
        let marker = run_dir.join(format!("seen-tmpdir-worker-{worker_idx}"));
        let recorded = fs::read_to_string(&marker).expect("recorded worker TMPDIR");
        assert!(
            !Path::new(recorded.trim()).exists(),
            "worker TMPDIR must be cleaned up on exit: {recorded}"
        );
    }
}

/// Verify Display formatting for every new `ExecutionError` variant introduced for parallel workers.
fn assert_parallel_error_display() {
    let pkg = PackageName::try_new(String::from("demo")).expect("pkg");
    assert_eq!(
        ExecutionError::BaselineTimedOut {
            package: pkg,
            timeout_secs: 15,
        }
        .to_string(),
        "shared baseline for demo timed out after 15s"
    );
    assert_eq!(
        ExecutionError::InvalidParallelPlan.to_string(),
        "invalid parallel execution plan"
    );
    assert_eq!(
        ExecutionError::ParallelCancelled.to_string(),
        "parallel mutation campaign interrupted"
    );
    assert_eq!(
        ExecutionError::ParallelLifecycle {
            detail: String::from("bad phase"),
            worker: 2,
        }
        .to_string(),
        "worker 2 lifecycle failed: bad phase"
    );
    assert_eq!(
        ExecutionError::ParallelWorkerPanicked { worker: 1 }.to_string(),
        "mutation worker 1 panicked"
    );
}

/// Assert stem matching, linked-worktree `.git` file omission, workspace root mode snapshotting,
/// broken metadata fail-closed, and `RawParallelPlan` unknown-field rejection.
fn assert_static_isolation_helpers(dir: &Path, clear: &AtomicBool) {
    let empty_stems = BTreeSet::new();
    let demo_stems = BTreeSet::from([String::from("demo"), String::from("libhelper")]);
    assert!(!super::is_workspace_artifact("demo", &empty_stems));
    assert!(super::is_workspace_artifact("demo", &demo_stems));
    assert!(super::is_workspace_artifact(
        "libdemo-abc.rlib",
        &demo_stems
    ));
    assert!(super::is_workspace_artifact("demo.d", &demo_stems));
    assert!(super::is_workspace_artifact("libhelper", &demo_stems));
    assert!(super::is_workspace_artifact(
        "libhelper-abc.rlib",
        &demo_stems
    ));
    assert!(super::is_workspace_artifact(
        "liblibhelper-abc.rlib",
        &demo_stems
    ));
    assert!(!super::is_workspace_artifact(
        "libserde-abc.rlib",
        &demo_stems
    ));
    assert!(!super::is_workspace_artifact(
        "demo_extra-123.rlib",
        &demo_stems
    ));
    // Linked Git worktree `.git` regular file, `.verus-mutants`, and Cargo `target/` dirs must be
    // omitted while non-Cargo `src/target/` files are tracked.
    let wt_src = dir.join("linked-wt-src");
    let wt_dst = dir.join("linked-wt-dst");
    fs::create_dir_all(wt_src.join("src/target")).expect("wt src/target");
    fs::create_dir_all(wt_src.join(".verus-mutants")).expect("wt .verus-mutants");
    fs::create_dir_all(wt_src.join("target")).expect("wt root target");
    fs::create_dir_all(wt_src.join("sub/target")).expect("wt sub target");
    fs::write(wt_src.join(".git"), "gitdir: /elsewhere/worktrees/wt\n").expect("wt .git file");
    fs::write(wt_src.join(".verus-mutants/state"), "skip").expect("wt vm state");
    fs::write(wt_src.join("target/build"), "skip").expect("wt root target file");
    fs::write(wt_src.join("sub/Cargo.toml"), "[package]\nname=\"s\"\n").expect("wt sub cargo");
    fs::write(wt_src.join("sub/target/build"), "skip").expect("wt sub target file");
    fs::write(wt_src.join("src/lib.rs"), "pub fn wt() {}\n").expect("wt lib");
    fs::write(wt_src.join("src/target/mod.rs"), "pub fn keep() {}\n").expect("wt src/target");
    copy_workspace(&wt_src, &wt_dst, &[], clear, clear).expect("copy linked worktree");
    assert!(!wt_dst.join(".git").exists());
    assert!(!wt_dst.join(".verus-mutants").exists());
    assert!(!wt_dst.join("target").exists());
    assert!(!wt_dst.join("sub/target").exists());
    assert!(wt_dst.join("src/target/mod.rs").is_file());
    let wt_snap = snapshot_worker_tree(&wt_src).expect("snapshot with .git file");
    assert!(!wt_snap.contains_key(Path::new(".git")));
    assert!(!wt_snap.contains_key(Path::new(".verus-mutants")));
    assert!(!wt_snap.contains_key(Path::new("target")));
    assert!(!wt_snap.contains_key(Path::new("sub/target")));
    assert!(wt_snap.contains_key(Path::new("src/target/mod.rs")));
    assert!(
        wt_snap.contains_key(Path::new("")),
        "workspace root directory mode must be recorded in snapshot_worker_tree"
    );
    let orig_root_mode = fs::metadata(&wt_src)
        .expect("wt_src meta")
        .permissions()
        .mode();
    fs::set_permissions(&wt_src, fs::Permissions::from_mode(0o700)).expect("chmod root 0700");
    let chmod_snap = snapshot_worker_tree(&wt_src).expect("snapshot after root chmod");
    fs::set_permissions(&wt_src, fs::Permissions::from_mode(orig_root_mode))
        .expect("restore root mode");
    assert_ne!(
        wt_snap.get(Path::new("")),
        chmod_snap.get(Path::new("")),
        "changing workspace root mode must change snapshot_worker_tree"
    );
    // Broken Cargo.toml / failing cargo metadata --locked fails closed.
    let broken_meta = dir.join("broken-meta");
    fs::create_dir_all(&broken_meta).expect("broken meta dir");
    fs::write(broken_meta.join("Cargo.toml"), "not valid toml [[[").expect("bad manifest");
    assert!(matches!(
        collect_local_packages(&broken_meta, Path::new("cargo")),
        LocalPackages::Failed
    ));
    // RawParallelPlan rejects unknown fields (`deny_unknown_fields`).
    let _unknown_err = serde_json::from_str::<RawParallelPlan>(
        r#"{"jobs":2,"target":"/tmp/t","verus_threads":1,"workers":2,"extra":true}"#,
    )
    .expect_err("unknown field in RawParallelPlan must be rejected");
}

/// Exercise plan validation, duplicate rejection, cancellation, symlink/self-copy defense,
/// contamination, exit-code parity, shard membership, timeout teardown, and panic cancellation.
#[expect(
    clippy::too_many_lines,
    reason = "consolidates targeted coordinator error and isolation regressions in one fixture"
)]
pub(super) fn coordinator_error_and_isolation_cases() {
    assert_parallel_error_display();
    let dir = tempfile::tempdir().expect("error fixture");
    let (root, tree) = fixture_workspace(dir.path());
    let first = challenge("m-a");
    let second = challenge("m-b");
    let selected = [first.clone(), second];
    let cargo = write_fake_cargo_and_libtest(dir.path(), &root);
    let lifecycle = dir.path().join("lifecycle-hook");
    write_lifecycle_script(&lifecycle);
    let cancelled = AtomicBool::new(true);
    let clear = AtomicBool::new(false);
    let empty_stems = BTreeSet::new();
    assert_static_isolation_helpers(dir.path(), &clear);
    assert!(matches!(
        copy_workspace(&root, &dir.path().join("c-ws"), &[], &cancelled, &clear),
        Err(ExecutionError::ParallelCancelled)
    ));
    assert!(matches!(
        seed_target_dir(
            &root.join("target"),
            &dir.path().join("c-tgt"),
            &empty_stems,
            &[],
            &cancelled,
            &clear
        ),
        Err(ExecutionError::ParallelCancelled)
    ));
    // Self-copy exclusion prevents recursing into an excluded directory inside source_root.
    let self_inside = root.join("nested-self");
    fs::create_dir_all(&self_inside).expect("nested-self");
    fs::write(self_inside.join("marker"), "skip").expect("marker");
    let excluded = collect_excluded_paths(&[&self_inside]);
    let copy_dst = dir.path().join("self-excluded-copy");
    copy_workspace(&root, &copy_dst, &excluded, &clear, &clear).expect("excluded copy");
    assert!(!copy_dst.join("nested-self").exists());
    // Recursive copy fallback + remove_existing_path rejects absolute, escaping, and excluded symlinks.
    let fb_src = dir.path().join("fb-src");
    let fb_dst = dir.path().join("fb-dst");
    fs::create_dir_all(fb_src.join("sub")).expect("fb sub");
    fs::create_dir_all(fb_src.join("skip-sub")).expect("fb skip-sub");
    fs::write(fb_src.join("sub/file"), "ok").expect("fb file");
    fs::write(fb_src.join("skip-sub/secret"), "skip").expect("fb skip file");
    let fb_root = fb_src.canonicalize().expect("canon fb");
    symlink(Path::new("sub/file"), fb_src.join("ok-link")).expect("safe relative link");
    symlink(fb_root.join("sub/file"), fb_src.join("abs-link")).expect("absolute link");
    symlink(Path::new("skip-sub/secret"), fb_src.join("excl-link")).expect("excluded-target link");
    symlink(
        dir.path().join("outside-secret.txt"),
        fb_src.join("bad-link"),
    )
    .expect("bad link");
    let fb_excluded = collect_excluded_paths(&[&fb_root.join("skip-sub")]);
    copy_tree_recursive(&fb_root, &fb_dst, &fb_root, &fb_excluded, &clear, &clear)
        .expect("recursive copy");
    let _ok_meta = fb_dst
        .join("ok-link")
        .symlink_metadata()
        .expect("safe relative symlink must be preserved");
    let _abs_err = fb_dst
        .join("abs-link")
        .symlink_metadata()
        .expect_err("absolute symlink into live target must be omitted");
    let _excl_err = fb_dst
        .join("excl-link")
        .symlink_metadata()
        .expect_err("symlink into excluded subtree must be omitted");
    let _bad_err = fb_dst
        .join("bad-link")
        .symlink_metadata()
        .expect_err("escaping symlink must be omitted");
    remove_existing_path(&fb_dst.join("ok-link")).expect("remove symlink");
    let _removed_err = fb_dst
        .join("ok-link")
        .symlink_metadata()
        .expect_err("removed symlink must not exist");
    remove_existing_path(&fb_dst).expect("remove dir");
    assert!(!fb_dst.exists());
    // Direct plan, empty selection, duplicate, and cancellation rejections through parallel_coordinator.
    let bad_dir = dir.path().join("bad-plan");
    fs::create_dir_all(&bad_dir).expect("bad plan dir");
    let _journal = Journal::create(&bad_dir, &tree).expect("journal");
    let empty_campaign = Campaign {
        root: root.clone(),
        tree: tree.clone(),
        output: bad_dir.clone(),
        selected: Vec::new(),
    };
    fs::write(
        bad_dir.join("campaign.json"),
        serde_json::to_vec(&empty_campaign).expect("empty campaign"),
    )
    .expect("write empty campaign");
    assert!(matches!(
        parallel_coordinator(&bad_dir),
        Err(ExecutionError::EmptySelection)
    ));
    let campaign = Campaign {
        root: root.clone(),
        tree: tree.clone(),
        output: bad_dir.clone(),
        selected: selected.to_vec(),
    };
    fs::write(
        bad_dir.join("campaign.json"),
        serde_json::to_vec(&campaign).expect("campaign"),
    )
    .expect("write campaign");
    for (jobs, workers, threads) in [(2, 1, 1), (4, 3, 1), (2, 2, 2)] {
        let invalid = RawParallelPlan {
            jobs: NonZeroUsize::new(jobs).expect("jobs"),
            target: root.join("target"),
            verus_threads: NonZeroUsize::new(threads).expect("threads"),
            workers: NonZeroUsize::new(workers).expect("workers"),
        };
        fs::write(
            bad_dir.join(PLAN_FILE),
            serde_json::to_vec(&invalid).expect("invalid plan"),
        )
        .expect("write invalid plan");
        assert!(matches!(
            parallel_coordinator(&bad_dir),
            Err(ExecutionError::InvalidParallelPlan)
        ));
    }
    let valid_plan = RawParallelPlan {
        jobs: NonZeroUsize::new(2).expect("2"),
        target: root.join("target"),
        verus_threads: NonZeroUsize::MIN,
        workers: NonZeroUsize::new(2).expect("2"),
    };
    fs::write(
        bad_dir.join(PLAN_FILE),
        serde_json::to_vec(&valid_plan).expect("valid plan"),
    )
    .expect("write valid plan");
    let dup_campaign = Campaign {
        root: root.clone(),
        tree: tree.clone(),
        output: bad_dir.clone(),
        selected: vec![first.clone(), first],
    };
    fs::write(
        bad_dir.join("campaign.json"),
        serde_json::to_vec(&dup_campaign).expect("dup"),
    )
    .expect("write dup");
    let baseline = BaselineRunner::InProcess {
        cargo: &cargo,
        verifier: Path::new("cargo-verus"),
    };
    assert!(matches!(
        parallel_coordinator_with(
            &bad_dir,
            &cargo,
            &baseline,
            None,
            &lifecycle,
            &clear,
            &mut Vec::new()
        ),
        Err(ExecutionError::DuplicateChallenge)
    ));
    fs::write(
        bad_dir.join("campaign.json"),
        serde_json::to_vec(&campaign).expect("restore campaign"),
    )
    .expect("restore campaign");
    assert!(matches!(
        parallel_coordinator_with(
            &bad_dir,
            &cargo,
            &baseline,
            None,
            &lifecycle,
            &cancelled,
            &mut Vec::new()
        ),
        Err(ExecutionError::ParallelCancelled)
    ));
    // Exercise bad lifecycle, source contamination, exit mismatch, wrong shard ID, and delayed error priority.
    assert_runner_error_modes(
        &bad_dir,
        dir.path(),
        &cargo,
        &baseline,
        &lifecycle,
        &selected,
    );
    assert_worker_supervisor_errors(dir.path(), &root, &tree, &selected);
    assert_timeout_teardown_and_panic(dir.path(), &root, &tree, &selected, &cargo, &lifecycle);
}

/// Exercise every worker failure mode through `parallel_coordinator_with`.
#[expect(
    clippy::too_many_lines,
    reason = "covers all 8 worker failure modes and direct parse/merge error boundaries in one fixture"
)]
fn assert_runner_error_modes(
    run_dir: &Path,
    work_dir: &Path,
    cargo: &Path,
    baseline: &BaselineRunner<'_>,
    lifecycle: &Path,
    selected: &[Challenge],
) {
    let clear = AtomicBool::new(false);
    for (tag, mode) in [
        ("bad-lc", FakeRunnerMode::BadLifecycle),
        ("contam", FakeRunnerMode::ContaminateTree),
        ("contam-chmod", FakeRunnerMode::ContaminateChmod),
        ("contam-dir", FakeRunnerMode::ContaminateEmptyDir),
        ("exit-mm", FakeRunnerMode::ExitMismatch),
        ("exit-two", FakeRunnerMode::ExitCodeTwo),
        ("wrong-id", FakeRunnerMode::WrongShardId),
        ("delay-err", FakeRunnerMode::DelayedWorkerZeroFailOne),
    ] {
        let runner_path = work_dir.join(format!("runner-{tag}"));
        write_fake_runner(&runner_path, selected, mode, 1);
        let override_bin = OsString::from(&runner_path);
        let err = parallel_coordinator_with(
            run_dir,
            cargo,
            baseline,
            Some(&override_bin),
            lifecycle,
            &clear,
            &mut Vec::new(),
        )
        .expect_err("error mode must fail closed");
        let matched = match mode {
            FakeRunnerMode::BadLifecycle => {
                let preserved = run_dir
                    .join("worker-logs/worker-0/baseline-err.log")
                    .is_file()
                    || run_dir
                        .join("worker-logs/worker-1/baseline-err.log")
                        .is_file();
                assert!(
                    preserved,
                    "worker failure logs must be preserved before scratch cleanup"
                );
                matches!(
                    &err,
                    ExecutionError::ParallelLifecycle {
                        detail: _detail,
                        worker: _worker
                    }
                )
            }
            FakeRunnerMode::ContaminateTree
            | FakeRunnerMode::ContaminateChmod
            | FakeRunnerMode::ContaminateEmptyDir => matches!(
                &err,
                ExecutionError::ParallelLifecycle {
                    detail,
                    worker: _worker
                } if detail.contains("contaminated")
            ),
            FakeRunnerMode::ExitMismatch | FakeRunnerMode::ExitCodeTwo => {
                matches!(&err, ExecutionError::RunnerExitDisagrees)
            }
            FakeRunnerMode::WrongShardId => {
                matches!(&err, ExecutionError::UnexpectedOrDuplicateResult)
            }
            FakeRunnerMode::DelayedWorkerZeroFailOne => matches!(
                &err,
                ExecutionError::RunnerReportParse {
                    diagnostic: _diag,
                    source: _src
                }
            ),
            FakeRunnerMode::AllProof
            | FakeRunnerMode::AllSurvivedWithLog
            | FakeRunnerMode::Mixed => false,
        };
        assert!(matched, "unexpected error for {tag}: {err:?}");
    }
    // Complete survived report with signal termination (`code() == None`) must fail closed.
    let survived_rows: Vec<Value> = selected
        .iter()
        .map(|item| json!({"mutant": item.candidate, "outcome": "survived"}))
        .collect();
    let schema_ver: u64 = 1;
    let complete_survived_json =
        serde_json::to_vec(&json!({"schema_version": schema_ver, "results": survived_rows}))
            .expect("complete survived json");
    let signal_killed = Output {
        status: ExitStatus::from_raw(9),
        stdout: complete_survived_json,
        stderr: Vec::new(),
    };
    assert!(matches!(
        parse_worker_results(&signal_killed, selected, 0, work_dir, run_dir),
        Err(ExecutionError::RunnerExitDisagrees)
    ));
    // Direct parse_worker_results & merge_worker_reports error boundaries.
    let bad_schema = Output {
        status: ExitStatus::default(),
        stdout: br#"{"schema_version":99,"results":[]}"#.to_vec(),
        stderr: Vec::new(),
    };
    assert!(matches!(
        parse_worker_results(&bad_schema, selected, 0, work_dir, run_dir),
        Err(ExecutionError::InvalidRunnerReport { diagnostic: _diag })
    ));
    let missing_rows = Output {
        status: ExitStatus::default(),
        stdout: br#"{"schema_version":1,"results":[]}"#.to_vec(),
        stderr: Vec::new(),
    };
    assert!(matches!(
        parse_worker_results(&missing_rows, selected, 0, work_dir, run_dir),
        Err(ExecutionError::MissingMutantResults { ids }) if ids.len() == 2
    ));
    assert!(matches!(
        merge_worker_reports(vec![vec![json!({"outcome":"survived"})]]),
        Err(ExecutionError::MissingMutantId)
    ));
}

/// Exercise shared baseline timeout teardown, live-child `WorkerChildGuard`, and `CancelOnDrop` on panic.
fn assert_timeout_teardown_and_panic(
    work_dir: &Path,
    root: &Path,
    tree: &GitTreeId,
    selected: &[Challenge],
    cargo: &Path,
    lifecycle: &Path,
) {
    // `.verus-mutants.toml` baseline_timeout_seconds & timeout_seconds resolution.
    fs::write(
        root.join(".verus-mutants.toml"),
        "[verification]\ntimeout_seconds = 9\nbaseline_timeout_seconds = 1\n",
    )
    .expect("write timeout config");
    assert_eq!(
        baseline_timeout(root).expect("parse baseline timeout"),
        Duration::from_secs(1)
    );
    fs::write(
        root.join(".verus-mutants.toml"),
        "[verification]\ntimeout_seconds = 7\n",
    )
    .expect("write fallback timeout config");
    assert_eq!(
        baseline_timeout(root).expect("parse fallback timeout"),
        Duration::from_secs(7)
    );
    fs::write(
        root.join(".verus-mutants.toml"),
        "[verification]\ntimeout_seconds = 0\n",
    )
    .expect("write zero timeout config");
    assert_eq!(
        baseline_timeout(root).expect("parse explicit zero timeout"),
        Duration::from_secs(0)
    );
    fs::remove_file(root.join(".verus-mutants.toml")).expect("clean config");
    // Hanging shared baseline subprocess times out and tears down cleanly.
    let hang_exe = work_dir.join("hang-oracle");
    write_test_executable(&hang_exe, "#!/bin/sh\nsleep 30\n").expect("write hang oracle");
    let timeout_dir = work_dir.join("timeout-run");
    let _budget = seed_run_dir(&timeout_dir, root, tree, selected, 2);
    let sub_runner = BaselineRunner::Subprocess {
        exe: &hang_exe,
        timeout_override: Some(Duration::from_millis(150)),
    };
    let timeout_err = parallel_coordinator_with(
        &timeout_dir,
        cargo,
        &sub_runner,
        None,
        lifecycle,
        &AtomicBool::new(false),
        &mut Vec::new(),
    )
    .expect_err("hanging shared baseline must time out");
    assert!(matches!(
        &timeout_err,
        ExecutionError::BaselineTimedOut {
            package,
            timeout_secs: _secs
        } if package.as_str() == "demo"
    ));
    // WorkerChildGuard escalates to SIGKILL and reaps a TERM-ignoring descendant on drop.
    let trap_ready = work_dir.join("trap-ready");
    let mut ignore_term = Command::new("/bin/sh");
    ignore_term
        .args(["-c", "trap '' TERM; : > \"$1\"; sleep 30", "_"])
        .arg(&trap_ready)
        .process_group(0);
    let term_child = ignore_term.spawn().expect("spawn TERM-ignoring sleeper");
    let term_pid =
        Pid::from_raw(i32::try_from(term_child.id()).expect("pid fits i32")).expect("positive pid");
    let guard = WorkerChildGuard::new(term_child, Duration::from_millis(120));
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(5))
        .expect("deadline");
    while !trap_ready.is_file() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for trap '' TERM readiness file"
        );
        thread::sleep(Duration::from_millis(10));
    }
    drop(guard);
    assert_eq!(test_kill_process(term_pid), Err(Errno::SRCH));
    // CancelOnDrop latches local_cancel even when a worker panics.
    let local = AtomicBool::new(false);
    let panicked = thread::scope(|scope| {
        scope
            .spawn(|| {
                let _guard = CancelOnDrop::new(&local);
                let empty: [u8; 0] = [];
                let _boom = empty.first().expect("simulated worker panic");
            })
            .join()
    });
    assert!(panicked.is_err());
    assert!(local.load(Ordering::Acquire));
}

/// Exercise `WorkerSupervisor` phase ordering, unknown ID, bytes mismatch, and active-at-exit errors.
fn assert_worker_supervisor_errors(
    work_dir: &Path,
    root: &Path,
    tree: &GitTreeId,
    selected: &[Challenge],
) {
    let clone_src = work_dir.join("sup-clone");
    let clear = AtomicBool::new(false);
    copy_workspace(root, &clone_src, &[], &clear, &clear).expect("copy supervisor clone");
    let jdir = work_dir.join("sup-journal");
    fs::create_dir_all(&jdir).expect("mkdir jdir");
    let journal = Journal::create(&jdir, tree).expect("create journal");
    let mut sup = super::WorkerSupervisor::new(0, &clone_src, selected, &journal)
        .expect("init worker supervisor");
    let unknown = MutantId::try_new(String::from("unknown-id")).expect("valid id");
    assert!(matches!(
        sup.observe(LifecyclePhase::Prepare, &unknown),
        Err(ExecutionError::ParallelLifecycle {
            detail: _detail,
            worker: 0
        })
    ));
    let first = selected.first().expect("first selected mutant");
    sup.observe(LifecyclePhase::Prepare, &first.candidate.id)
        .expect("prepare succeeds");
    // Unmutated file at `applied` must be rejected.
    assert!(matches!(
        sup.observe(LifecyclePhase::Applied, &first.candidate.id),
        Err(ExecutionError::ParallelLifecycle {
            detail: _detail,
            worker: 0
        })
    ));
    // Active mutant remaining when worker exits must be visible as active.
    assert!(sup.active.is_some());
    // Out-of-order Restored before Applied must also fail closed.
    assert!(matches!(
        sup.observe(LifecyclePhase::Restored, &first.candidate.id),
        Err(ExecutionError::ParallelLifecycle {
            detail: _detail,
            worker: 0
        })
    ));
    // Duplicate Prepare while an active edit is open must fail closed.
    assert!(matches!(
        sup.observe(LifecyclePhase::Prepare, &first.candidate.id),
        Err(ExecutionError::ParallelLifecycle {
            detail: _detail,
            worker: 0
        })
    ));
}

/// Initialize a minimal Git repo in `root` with a committed tree and return `(canonical_root, tree)`.
fn init_real_git_crate(root: &Path, files: &[(&str, &str)]) -> (PathBuf, GitTreeId) {
    for &(rel, body) in files {
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(dest, body).expect("write file");
    }
    let cargo_status = Command::new("cargo")
        .current_dir(root)
        .args(["generate-lockfile", "--offline"])
        .status()
        .expect("generate lockfile");
    assert!(cargo_status.success());
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["add", "."],
        &["commit", "-q", "-m", "init"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(args)
                .status()
                .expect("git")
                .success()
        );
    }
    let tree_out = Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "HEAD:"])
        .output()
        .expect("tree");
    let tree = GitTreeId::try_new(
        String::from_utf8(tree_out.stdout)
            .expect("utf8")
            .trim()
            .to_owned(),
    )
    .expect("tree id");
    (root.canonicalize().expect("canon"), tree)
}

/// Build a real `Challenge` for one replacement in `src/lib.rs`.
fn real_challenge(
    id: &str,
    pkg: &str,
    fn_name: &str,
    src: &str,
    original: &str,
    replacement: &str,
) -> Challenge {
    let start = src.find(original).expect("find original");
    let end = start.checked_add(original.len()).expect("end");
    Challenge {
        candidate: Candidate {
            id: MutantId::try_new(id.to_owned()).expect("id"),
            campaign: MutationCampaign::Rust,
            package: PackageName::try_new(pkg.to_owned()).expect("pkg"),
            file: SourcePath::try_new(String::from("src/lib.rs")).expect("path"),
            function: Some(fn_name.to_owned()),
            substitution: Arc::new(
                SourceSubstitution::try_new(
                    EditSpan::try_new(start, end).expect("span"),
                    original.to_owned(),
                    replacement.to_owned(),
                )
                .expect("substitution"),
            ),
        },
        external_property: None,
        external_unit: None,
        target_kind: TargetKind::Lib,
        target_name: TargetName::try_new(pkg.replace('-', "_")).expect("target"),
        unit_prefixes: vec![TestPrefix::try_new(format!("tests::{fn_name}::")).expect("u")],
        property_prefixes: vec![TestPrefix::try_new(format!("proptests::{fn_name}::")).expect("p")],
        verus_verified: false,
    }
}

/// Real Cargo regressions for Opus P0-1 (`.git` false kills), Opus P0-2 (fixed-lockfile contention),
/// and Opus P1-1 (2-member workspace `CARGO_MANIFEST_DIR` + `build.rs` `rustc-env`).
pub(super) fn real_cargo_soundness_regressions() {
    assert_p0_1_dot_git_clone_baseline_fails_closed();
    assert_p0_2_fixed_lockfile_serialized_no_false_kills();
    assert_p1_1_workspace_member_manifest_and_build_script_isolated();
    assert_composed_real_oracle_serial_parallel_parity();
}

/// P0-1: A test asserting `.git` exists passes live baseline but MUST fail worker baseline (never false-kill).
fn assert_p0_1_dot_git_clone_baseline_fails_closed() {
    let dir = tempfile::tempdir().expect("p0-1 dir");
    let lib_src = concat!(
        "pub fn gt_ten(a: i32) -> bool { a > 10 }\n",
        "#[cfg(test)] mod tests { mod gt_ten { #[test] fn needs_git() { assert!(std::path::Path::new(\".git\").exists()); } } }\n",
        "#[cfg(test)] mod proptests { mod gt_ten { #[test] fn needs_git() { assert!(std::path::Path::new(\".git\").exists()); } } }\n",
    );
    let (live_root, tree) = init_real_git_crate(
        &dir.path().join("live"),
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"gitdep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("src/lib.rs", lib_src),
        ],
    );
    let out_dir = live_root.join("target/rti/run-p01");
    fs::create_dir_all(&out_dir).expect("out dir");
    let _journal = Journal::create(&out_dir, &tree).expect("journal");
    let item = real_challenge("M-git", "gitdep", "gt_ten", lib_src, ">", ">=");
    let live_campaign = Campaign {
        root: live_root.clone(),
        tree: tree.clone(),
        output: out_dir.clone(),
        selected: vec![item],
    };
    fs::write(
        out_dir.join("campaign.json"),
        serde_json::to_vec(&live_campaign).expect("live campaign"),
    )
    .expect("write live campaign");
    let baseline_req = OracleRequest::parse("baseline", "gitdep").expect("baseline req");
    oracle_with(
        &out_dir,
        &baseline_req,
        Path::new("cargo"),
        Path::new("cargo-verus"),
        None,
        &mut Vec::new(),
    )
    .expect("live baseline passes because .git exists");
    // Materialize a `.git`-less worker clone and invoke `worker-baseline`.
    let worker_src = dir.path().join("worker/source");
    let worker_run = dir.path().join("worker/run");
    let clear = AtomicBool::new(false);
    copy_workspace(&live_root, &worker_src, &[], &clear, &clear).expect("copy clone");
    fs::create_dir_all(&worker_run).expect("worker run");
    let worker_campaign = Campaign {
        root: worker_src.canonicalize().expect("canon worker"),
        tree,
        output: out_dir,
        selected: live_campaign.selected,
    };
    fs::write(
        worker_run.join("campaign.json"),
        serde_json::to_vec(&worker_campaign).expect("worker campaign"),
    )
    .expect("write worker campaign");
    let worker_req = OracleRequest::parse("worker-baseline", "gitdep").expect("worker req");
    let err = oracle_with(
        &worker_run,
        &worker_req,
        Path::new("cargo"),
        Path::new("cargo-verus"),
        None,
        &mut Vec::new(),
    )
    .expect_err(
        "worker clone missing .git must fail baseline closed instead of false-killing mutants",
    );
    assert!(matches!(
        err,
        ExecutionError::BaselineTestsFailed {
            stderr: _stderr,
            stdout: _stdout
        }
    ));
}

/// Evaluate one mutant inside an isolated clone using the real `worker-mutant` oracle phase.
fn run_real_worker_mutant_in_clone(
    scratch_base: &Path,
    live_root: &Path,
    tree: &GitTreeId,
    out_dir: &Path,
    lib_src: &str,
    item: &Challenge,
    check_worker_baseline: bool,
) -> CheckEvidence {
    let w_src = scratch_base.join("source");
    let w_run = scratch_base.join("run");
    let clear = AtomicBool::new(false);
    copy_workspace(live_root, &w_src, &[], &clear, &clear).expect("copy");
    fs::create_dir_all(&w_run).expect("mkdir run");
    let w_campaign = Campaign {
        root: w_src.canonicalize().expect("canon"),
        tree: tree.clone(),
        output: out_dir.to_path_buf(),
        selected: vec![item.clone()],
    };
    fs::write(
        w_run.join("campaign.json"),
        serde_json::to_vec(&w_campaign).expect("w campaign"),
    )
    .expect("write w campaign");
    if check_worker_baseline {
        let wb_req = OracleRequest::parse("worker-baseline", item.candidate.package.as_str())
            .expect("worker baseline req");
        oracle_with(
            &w_run,
            &wb_req,
            Path::new("cargo"),
            Path::new("cargo-verus"),
            None,
            &mut Vec::new(),
        )
        .expect("worker baseline passes");
    }
    let mutated = lib_src.replacen(
        item.candidate.substitution.original(),
        item.candidate.substitution.replacement(),
        1,
    );
    fs::write(w_src.join("src/lib.rs"), mutated).expect("apply mutant");
    let id = &item.candidate.id;
    let req = OracleRequest::parse("worker-mutant", id.as_inner()).expect("req");
    oracle_with(
        &w_run,
        &req,
        Path::new("cargo"),
        Path::new("cargo-verus"),
        None,
        &mut Vec::new(),
    )
    .expect("serialized worker mutant completes");
    let obs: Observation =
        serde_json::from_slice(&fs::read(out_dir.join(format!("{id}.json"))).expect("receipt"))
            .expect("parse receipt");
    obs.evidence
}

/// P0-2: Two concurrent workers running tests that acquire the same fixed lockfile must serialize
/// suite execution and report surviving mutants (zero false `resource busy` kills).
fn assert_p0_2_fixed_lockfile_serialized_no_false_kills() {
    let dir = tempfile::tempdir().expect("p0-2 dir");
    let unit_lock = dir.path().join("unit-fixed.lock");
    let prop_lock = dir.path().join("prop-fixed.lock");
    let lib_src = format!(
        concat!(
            "pub fn gt_ten(a: i32) -> bool {{ a > 10 }}\n",
            "#[cfg(test)] fn take_lock(path: &str) {{\n",
            "    use std::fs::OpenOptions;\n",
            "    let f = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path).expect(\"open\");\n",
            "    f.try_lock().expect(\"exclusive fixed lockfile must not collide across workers\");\n",
            "    std::thread::sleep(std::time::Duration::from_millis(80));\n",
            "}}\n",
            "#[cfg(test)] mod tests {{ mod gt_ten {{ #[test] fn lock_only() {{ super::super::take_lock({unit_lock:?}); }} }} }}\n",
            "#[cfg(test)] mod proptests {{ mod gt_ten {{ #[test] fn lock_only() {{ super::super::take_lock({prop_lock:?}); }} }} }}\n",
        ),
        unit_lock = unit_lock.to_str().expect("utf8 unit lock path"),
        prop_lock = prop_lock.to_str().expect("utf8 prop lock path"),
    );
    let (live_root, tree) = init_real_git_crate(
        &dir.path().join("live"),
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"lockfx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("src/lib.rs", &lib_src),
        ],
    );
    let out_dir = live_root.join("target/rti/run-p02");
    fs::create_dir_all(&out_dir).expect("out dir");
    let _journal = Journal::create(&out_dir, &tree).expect("journal");
    let m1 = real_challenge(
        "M-lock-1", "lockfx", "gt_ten", &lib_src, "a > 10", "a >= 10",
    );
    let m2 = real_challenge("M-lock-2", "lockfx", "gt_ten", &lib_src, "a > 10", "a < 10");
    let live_campaign = Campaign {
        root: live_root.clone(),
        tree: tree.clone(),
        output: out_dir.clone(),
        selected: vec![m1.clone(), m2.clone()],
    };
    fs::write(
        out_dir.join("campaign.json"),
        serde_json::to_vec(&live_campaign).expect("campaign"),
    )
    .expect("write live campaign");
    let baseline_req = OracleRequest::parse("baseline", "lockfx").expect("baseline");
    oracle_with(
        &out_dir,
        &baseline_req,
        Path::new("cargo"),
        Path::new("cargo-verus"),
        None,
        &mut Vec::new(),
    )
    .expect("live baseline passes");
    let outcomes: Vec<CheckEvidence> = thread::scope(|scope| {
        let mut handles = Vec::new();
        for (idx, item) in [&m1, &m2].into_iter().enumerate() {
            let base = dir.path().join(format!("w{idx}"));
            let root_ref = &live_root;
            let tree_ref = &tree;
            let out_ref = &out_dir;
            let src_ref = &lib_src;
            handles.push(scope.spawn(move || {
                run_real_worker_mutant_in_clone(
                    &base, root_ref, tree_ref, out_ref, src_ref, item, false,
                )
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("join worker"))
            .collect()
    });
    assert_eq!(
        outcomes,
        vec![
            CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Survived),
            CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Survived),
        ],
        "serialized worker suites must never false-kill surviving mutants via lock collision"
    );
}

/// P1-1: Seeding a worker target must omit workspace member artifacts so `CARGO_MANIFEST_DIR`
/// and `build.rs` `rustc-env` reflect the worker clone rather than the live checkout.
fn assert_p1_1_workspace_member_manifest_and_build_script_isolated() {
    let dir = tempfile::tempdir().expect("p1-1 dir");
    let (live_root, _tree) = init_real_git_crate(
        &dir.path().join("live"),
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"helper\", \"demo\"]\nresolver = \"2\"\n",
            ),
            (
                "helper/Cargo.toml",
                "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            (
                "helper/build.rs",
                "fn main() { println!(\"cargo:rustc-env=HELPER_DIR={}\", std::env::var(\"CARGO_MANIFEST_DIR\").unwrap()); }\n",
            ),
            (
                "helper/src/lib.rs",
                "pub fn helper_dirs() -> (&'static str, &'static str) { (env!(\"CARGO_MANIFEST_DIR\"), env!(\"HELPER_DIR\")) }\n",
            ),
            (
                "demo/Cargo.toml",
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nhelper = { path = \"../helper\" }\n",
            ),
            (
                "demo/src/lib.rs",
                concat!(
                    "#[test] fn paths_are_local() {\n",
                    "    let (manifest_dir, build_dir) = helper::helper_dirs();\n",
                    "    let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();\n",
                    "    let expected = cwd.parent().unwrap().join(\"helper\");\n",
                    "    assert_eq!(std::path::Path::new(manifest_dir).canonicalize().unwrap(), expected);\n",
                    "    assert_eq!(std::path::Path::new(build_dir).canonicalize().unwrap(), expected);\n",
                    "}\n",
                ),
            ),
        ],
    );
    // Warm live target/ so live CARGO_MANIFEST_DIR is compiled into helper artifacts.
    assert!(
        Command::new("cargo")
            .current_dir(&live_root)
            .args(["test", "-p", "demo", "--lib"])
            .status()
            .expect("warm live workspace")
            .success()
    );
    let stems = match collect_local_packages(&live_root, Path::new("cargo")) {
        LocalPackages::Loaded {
            external_paths: _ext,
            stems,
        } => Some(stems),
        LocalPackages::Failed | LocalPackages::NoManifest => None,
    }
    .expect("valid workspace must load local packages");
    assert!(stems.contains("helper") && stems.contains("demo"));
    let worker_src = dir.path().join("worker/source");
    let worker_tgt = dir.path().join("worker/target");
    let clear = AtomicBool::new(false);
    copy_workspace(&live_root, &worker_src, &[], &clear, &clear).expect("copy workspace");
    seed_target_dir(
        &live_root.join("target"),
        &worker_tgt,
        &stems,
        &[],
        &clear,
        &clear,
    )
    .expect("seed target omitting workspace members");
    assert!(
        !worker_tgt.join("debug/build/helper").exists()
            && !worker_tgt.join("debug/build/demo").exists(),
        "local workspace member artifacts must be absent from seeded worker target before rebuild"
    );
    let status = Command::new("cargo")
        .current_dir(&worker_src)
        .env("CARGO_TARGET_DIR", &worker_tgt)
        .env("CARGO_BUILD_BUILD_DIR", &worker_tgt)
        .args(["test", "-p", "demo", "--lib"])
        .status()
        .expect("run demo test in clone");
    assert!(
        status.success(),
        "workspace member helper must recompile inside clone with clone-local CARGO_MANIFEST_DIR and build.rs env"
    );
    assert_p1_1_non_workspace_local_path_and_patch_deps();
}

/// Opus P1-1: Single-crate `demo -> helper` (non-workspace in-tree path dep) and `[patch.crates-io]`
/// in-tree path dep are both detected via `source == null` and omitted from target seeding.
fn assert_p1_1_non_workspace_local_path_and_patch_deps() {
    let dir = tempfile::tempdir().expect("p1-1 non-ws dir");
    let (single_root, _tree) = init_real_git_crate(
        &dir.path().join("single"),
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nhelper = { path = \"helper\" }\n",
            ),
            (
                "helper/Cargo.toml",
                "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            (
                "helper/src/lib.rs",
                "pub fn dir() -> &'static str { env!(\"CARGO_MANIFEST_DIR\") }\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "#[test] fn non_ws_helper_is_clone_local() {\n",
                    "    let expected = std::env::current_dir().unwrap().canonicalize().unwrap().join(\"helper\");\n",
                    "    assert_eq!(std::path::Path::new(helper::dir()).canonicalize().unwrap(), expected);\n",
                    "}\n",
                ),
            ),
        ],
    );
    assert!(
        Command::new("cargo")
            .current_dir(&single_root)
            .args(["test", "--lib"])
            .status()
            .expect("warm single crate")
            .success()
    );
    let stems = match collect_local_packages(&single_root, Path::new("cargo")) {
        LocalPackages::Loaded {
            external_paths: _ext,
            stems,
        } => Some(stems),
        LocalPackages::Failed | LocalPackages::NoManifest => None,
    }
    .expect("valid single crate must load local packages");
    assert!(
        stems.contains("helper") && stems.contains("demo"),
        "non-workspace in-tree path dep must be captured via source == null"
    );
    let worker_src = dir.path().join("single-worker/source");
    let worker_tgt = dir.path().join("single-worker/target");
    let clear = AtomicBool::new(false);
    copy_workspace(&single_root, &worker_src, &[], &clear, &clear).expect("copy single");
    seed_target_dir(
        &single_root.join("target"),
        &worker_tgt,
        &stems,
        &[],
        &clear,
        &clear,
    )
    .expect("seed single");
    assert!(!worker_tgt.join("debug/build/helper").exists());
    assert!(
        Command::new("cargo")
            .current_dir(&worker_src)
            .env("CARGO_TARGET_DIR", &worker_tgt)
            .env("CARGO_BUILD_BUILD_DIR", &worker_tgt)
            .args(["test", "--lib"])
            .status()
            .expect("test single in clone")
            .success()
    );
    // `[patch.crates-io]` path dependency (version-only `[dependencies]` entry) is `source == null`.
    let (patch_root, _ptree) = init_real_git_crate(
        &dir.path().join("patched"),
        &[
            (
                "Cargo.toml",
                concat!(
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
                    "[dependencies]\nvendored = \"0.1\"\n",
                    "[patch.crates-io]\nvendored = { path = \"vendor/vendored\" }\n",
                ),
            ),
            (
                "vendor/vendored/Cargo.toml",
                "[package]\nname = \"vendored\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("vendor/vendored/src/lib.rs", "pub fn ok() {}\n"),
            ("src/lib.rs", "pub fn run() { vendored::ok(); }\n"),
        ],
    );
    let patch_stems = match collect_local_packages(&patch_root, Path::new("cargo")) {
        LocalPackages::Loaded {
            external_paths: _ext,
            stems: loaded,
        } => Some(loaded),
        LocalPackages::Failed | LocalPackages::NoManifest => None,
    }
    .expect("valid patched crate must load local packages");
    assert!(patch_stems.contains("vendored") && patch_stems.contains("app"));
}

/// Run serial `baseline` + `mutant` real-oracle checks on `live_root` and return collected evidence.
fn run_real_serial_evidence(
    live_root: &Path,
    tree: &GitTreeId,
    serial_out: &Path,
    lib_src: &str,
    selected: &[Challenge],
) -> Vec<CheckEvidence> {
    fs::create_dir_all(serial_out).expect("serial out");
    let _serial_journal = Journal::create(serial_out, tree).expect("serial journal");
    let serial_campaign = Campaign {
        root: live_root.to_path_buf(),
        tree: tree.clone(),
        output: serial_out.to_path_buf(),
        selected: selected.to_vec(),
    };
    fs::write(
        serial_out.join("campaign.json"),
        serde_json::to_vec(&serial_campaign).expect("serial campaign"),
    )
    .expect("write serial campaign");
    let base_req = OracleRequest::parse("baseline", "parityfx").expect("baseline");
    oracle_with(
        serial_out,
        &base_req,
        Path::new("cargo"),
        Path::new("cargo-verus"),
        None,
        &mut Vec::new(),
    )
    .expect("serial baseline");
    let mut serial_evidence = Vec::new();
    for item in selected {
        let mutated = lib_src.replacen(
            item.candidate.substitution.original(),
            item.candidate.substitution.replacement(),
            1,
        );
        fs::write(live_root.join("src/lib.rs"), mutated).expect("write serial mutant");
        let req = OracleRequest::parse("mutant", item.candidate.id.as_inner()).expect("m req");
        oracle_with(
            serial_out,
            &req,
            Path::new("cargo"),
            Path::new("cargo-verus"),
            None,
            &mut Vec::new(),
        )
        .expect("serial mutant");
        let obs: Observation = serde_json::from_slice(
            &fs::read(serial_out.join(format!("{}.json", item.candidate.id))).expect("serial obs"),
        )
        .expect("parse serial obs");
        serial_evidence.push(obs.evidence);
        fs::write(live_root.join("src/lib.rs"), lib_src).expect("restore live");
    }
    serial_evidence
}

/// Composed real-oracle parity: serial `baseline`+`mutant` and parallel `baseline`+`worker-baseline`+`worker-mutant`
/// produce identical `CheckEvidence` for both killed and surviving mutants on the same crate.
fn assert_composed_real_oracle_serial_parallel_parity() {
    let dir = tempfile::tempdir().expect("parity dir");
    let lib_src = concat!(
        "pub fn add_one(x: i32) -> i32 { x + 1 }\n",
        "#[cfg(test)] mod tests { mod add_one { #[test] fn checks_positive() { assert_eq!(super::super::add_one(1), 2); } } }\n",
        "#[cfg(test)] mod proptests { mod add_one { #[test] fn checks_nonzero() { assert_eq!(super::super::add_one(2), 3); } } }\n",
    );
    let (live_root, tree) = init_real_git_crate(
        &dir.path().join("live"),
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"parityfx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("src/lib.rs", lib_src),
        ],
    );
    let m_killed = real_challenge("M-kill", "parityfx", "add_one", lib_src, "+ 1", "- 1");
    let m_surv = real_challenge(
        "M-surv",
        "parityfx",
        "add_one",
        lib_src,
        "x + 1",
        "x + 1 + 0",
    );
    let selected = vec![m_killed.clone(), m_surv.clone()];
    let serial_evidence = run_real_serial_evidence(
        &live_root,
        &tree,
        &live_root.join("target/rti/serial"),
        lib_src,
        &selected,
    );
    let par_out = live_root.join("target/rti/parallel");
    fs::create_dir_all(&par_out).expect("par out");
    let _par_journal = Journal::create(&par_out, &tree).expect("par journal");
    let par_campaign = Campaign {
        root: live_root.clone(),
        tree: tree.clone(),
        output: par_out.clone(),
        selected,
    };
    fs::write(
        par_out.join("campaign.json"),
        serde_json::to_vec(&par_campaign).expect("par campaign"),
    )
    .expect("write par campaign");
    let base_req = OracleRequest::parse("baseline", "parityfx").expect("baseline");
    oracle_with(
        &par_out,
        &base_req,
        Path::new("cargo"),
        Path::new("cargo-verus"),
        None,
        &mut Vec::new(),
    )
    .expect("parallel shared baseline");
    let par_evidence: Vec<CheckEvidence> = thread::scope(|scope| {
        let h0 = scope.spawn(|| {
            run_real_worker_mutant_in_clone(
                &dir.path().join("par-w0"),
                &live_root,
                &tree,
                &par_out,
                lib_src,
                &m_killed,
                true,
            )
        });
        let h1 = scope.spawn(|| {
            run_real_worker_mutant_in_clone(
                &dir.path().join("par-w1"),
                &live_root,
                &tree,
                &par_out,
                lib_src,
                &m_surv,
                true,
            )
        });
        vec![h0.join().expect("join w0"), h1.join().expect("join w1")]
    });
    assert_eq!(
        par_evidence, serial_evidence,
        "serial and parallel real-oracle evidence must match identically"
    );
}

/// Exercise every `ParallelFallbackReason` branch plus clean workspace acceptance.
#[expect(
    clippy::too_many_lines,
    reason = "covers all five fallback variants, transitive external path deps, and Dylint path boundaries"
)]
pub(super) fn compatibility_fallback_cases() {
    let dir = tempfile::tempdir().expect("fallback dir");
    let sha1 = GitTreeId::try_new("a".repeat(40)).expect("sha1 tree");
    let sha256 = GitTreeId::try_new("b".repeat(64)).expect("sha256 tree");
    let clean = dir.path().join("clean");
    fs::create_dir_all(clean.join("src")).expect("clean src");
    fs::write(
        clean.join("Cargo.toml"),
        "[package]\nname = \"clean\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("clean cargo");
    fs::write(clean.join("src/lib.rs"), "pub fn ok() {}\n").expect("clean lib");
    // Missing Cargo.lock fails `cargo metadata --locked` closed -> MetadataUnavailable.
    assert_eq!(
        compatibility_fallback(&clean, &sha1, &clean.join("target"), Path::new("cargo"))
            .expect("missing lock fails closed"),
        Some(ParallelFallbackReason::MetadataUnavailable)
    );
    assert!(
        Command::new("cargo")
            .current_dir(&clean)
            .args(["generate-lockfile", "--offline"])
            .status()
            .expect("generate lockfile")
            .success()
    );
    assert_eq!(
        compatibility_fallback(&clean, &sha1, &clean.join("target"), Path::new("cargo"))
            .expect("clean check"),
        None
    );
    // SHA-256 without `.rti-equivalents.toml` still runs in parallel.
    assert_eq!(
        compatibility_fallback(&clean, &sha256, &clean.join("target"), Path::new("cargo"))
            .expect("sha256 without policy"),
        None
    );
    // SHA-256 with `.rti-equivalents.toml` falls back cleanly to serial.
    fs::write(clean.join(".rti-equivalents.toml"), "equivalent = []\n").expect("empty policy");
    assert_eq!(
        compatibility_fallback(&clean, &sha256, &clean.join("target"), Path::new("cargo"))
            .expect("sha256 with policy"),
        Some(ParallelFallbackReason::Sha256EquivalencePolicy)
    );
    let custom_target = dir.path().join("custom-target");
    fs::create_dir_all(&custom_target).expect("custom target");
    // Dylint library under custom `target/`, default `target/`, relative outside root, inside
    // member `target/`, or a symlink lexically inside member `target/` triggers fallback;
    // an absolute external Dylint library outside both targets stays parallel.
    fs::create_dir_all(clean.join("sub/target/dylint")).expect("sub target dylint");
    fs::create_dir_all(clean.join("outside-target")).expect("outside-target");
    fs::write(clean.join("outside-target/libcustom.dylib"), "fake").expect("fake dylib");
    let ext_dylint = dir.path().join("external-dylint/libext.dylib");
    fs::create_dir_all(ext_dylint.parent().expect("ext parent")).expect("ext dylint dir");
    fs::write(&ext_dylint, "ext").expect("ext dylib");
    symlink(
        clean.join("outside-target/libcustom.dylib"),
        clean.join("sub/target/dylint/liblink.dylib"),
    )
    .expect("dylint symlink");
    fs::write(
        clean.join("sub/Cargo.toml"),
        "[package]\nname = \"sub\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("sub cargo");
    fs::write(
        clean.join(".rti-equivalents.toml"),
        format!(
            "[[equivalent]]\ndylint_library = \"{}\"\n",
            ext_dylint.display()
        ),
    )
    .expect("external absolute dylint policy");
    assert_eq!(
        compatibility_fallback(&clean, &sha1, &custom_target, Path::new("cargo"))
            .expect("external absolute dylint stays parallel"),
        None
    );
    let custom_dylint_lib = custom_target.join("dylint/libcustom.dylib");
    let custom_dylint_str = custom_dylint_lib.to_string_lossy().into_owned();
    for lib_path in [
        "target/dylint/libcustom.dylib",
        custom_dylint_str.as_str(),
        "../outside-lints/libcustom.dylib",
        "sub/target/dylint/libcustom.dylib",
        "sub/target/dylint/liblink.dylib",
    ] {
        fs::write(
            clean.join(".rti-equivalents.toml"),
            format!("[[equivalent]]\ndylint_library = \"{lib_path}\"\n"),
        )
        .expect("dylint policy");
        assert_eq!(
            compatibility_fallback(&clean, &sha1, &custom_target, Path::new("cargo"))
                .expect("dylint policy check"),
            Some(ParallelFallbackReason::DylintUnderTarget),
            "expected DylintUnderTarget for {lib_path}"
        );
    }
    fs::remove_file(clean.join(".rti-equivalents.toml")).expect("rm policy");
    fs::remove_dir_all(clean.join("sub/target")).expect("rm sub target");
    // Workspace symlinks: ignored inside `.git`, `.verus-mutants`, root `target/`, and member
    // `target/`; safe relative symlink stays parallel; absolute/escaping symlinks (including
    // inside non-Cargo `src/target/`) fall back.
    let canon_clean = clean.canonicalize().expect("canon clean");
    fs::create_dir_all(clean.join(".git")).expect("clean .git");
    fs::create_dir_all(clean.join(".verus-mutants")).expect("clean .verus-mutants");
    fs::create_dir_all(clean.join("target")).expect("clean target");
    fs::create_dir_all(clean.join("sub/target")).expect("clean sub target");
    symlink(canon_clean.join("src/lib.rs"), clean.join(".git/abs")).expect(".git abs");
    symlink(
        canon_clean.join("src/lib.rs"),
        clean.join(".verus-mutants/abs"),
    )
    .expect(".vm abs");
    symlink(canon_clean.join("src/lib.rs"), clean.join("target/abs")).expect("target abs");
    symlink(canon_clean.join("src/lib.rs"), clean.join("sub/target/abs")).expect("sub target abs");
    symlink("src/lib.rs", clean.join("safe_rel_lib.rs")).expect("safe rel link");
    assert_eq!(
        compatibility_fallback(&clean, &sha1, &custom_target, Path::new("cargo"))
            .expect("ignored dirs and safe rel symlink stay parallel"),
        None
    );
    fs::remove_dir_all(clean.join(".git")).expect("rm .git");
    fs::remove_dir_all(clean.join(".verus-mutants")).expect("rm .vm");
    fs::remove_dir_all(clean.join("target")).expect("rm target");
    fs::remove_dir_all(clean.join("sub/target")).expect("rm sub target");
    fs::remove_file(clean.join("safe_rel_lib.rs")).expect("rm safe rel link");
    fs::create_dir_all(clean.join("src/target")).expect("clean src/target");
    symlink(
        canon_clean.join("src/lib.rs"),
        clean.join("src/target/abs_in_src_target.rs"),
    )
    .expect("abs in src/target");
    assert_eq!(
        compatibility_fallback(&clean, &sha1, &custom_target, Path::new("cargo"))
            .expect("absolute symlink inside non-Cargo src/target must fall back"),
        Some(ParallelFallbackReason::WorkspaceSymlink)
    );
    fs::remove_dir_all(clean.join("src/target")).expect("rm src/target");
    symlink(canon_clean.join("src/lib.rs"), clean.join("abs_lib.rs")).expect("abs link");
    assert_eq!(
        compatibility_fallback(&clean, &sha1, &custom_target, Path::new("cargo"))
            .expect("absolute workspace symlink must fall back"),
        Some(ParallelFallbackReason::WorkspaceSymlink)
    );
    fs::remove_file(clean.join("abs_lib.rs")).expect("rm abs link");
    symlink("../outside.rs", clean.join("esc_lib.rs")).expect("escaping link");
    assert_eq!(
        compatibility_fallback(&clean, &sha1, &custom_target, Path::new("cargo"))
            .expect("escaping workspace symlink must fall back"),
        Some(ParallelFallbackReason::WorkspaceSymlink)
    );
    fs::remove_file(clean.join("esc_lib.rs")).expect("rm esc link");
    // Directory `dylint/` inside either custom target or default target triggers fallback independently.
    fs::create_dir_all(custom_target.join("dylint")).expect("custom target/dylint");
    assert_eq!(
        compatibility_fallback(&clean, &sha1, &custom_target, Path::new("cargo"))
            .expect("custom target/dylint dir check"),
        Some(ParallelFallbackReason::DylintUnderTarget)
    );
    fs::remove_dir_all(custom_target.join("dylint")).expect("rm custom target/dylint");
    fs::create_dir_all(clean.join("target/dylint")).expect("target/dylint");
    assert_eq!(
        compatibility_fallback(&clean, &sha1, &custom_target, Path::new("cargo"))
            .expect("default target/dylint dir check"),
        Some(ParallelFallbackReason::DylintUnderTarget)
    );
    fs::remove_dir_all(clean.join("target")).expect("rm target");
    // Direct AND transitive (`demo -> helper -> ../sib`) external path deps trigger ExternalPathDependency.
    let ext_dep = dir.path().join("external-dep");
    fs::create_dir_all(ext_dep.join("src")).expect("ext src");
    fs::write(
        ext_dep.join("Cargo.toml"),
        "[package]\nname = \"ext\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("ext cargo");
    fs::write(ext_dep.join("src/lib.rs"), "pub fn ext() {}\n").expect("ext lib");
    let app = dir.path().join("app");
    fs::create_dir_all(app.join("helper/src")).expect("helper src");
    fs::create_dir_all(app.join("src")).expect("app src");
    fs::write(
        app.join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\next = { path = \"../../external-dep\" }\n",
    )
    .expect("helper cargo");
    fs::write(
        app.join("helper/src/lib.rs"),
        "pub fn h() { ext::ext(); }\n",
    )
    .expect("helper lib");
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nhelper = { path = \"helper\" }\n",
    )
    .expect("app cargo");
    fs::write(app.join("src/lib.rs"), "pub fn app() { helper::h(); }\n").expect("app lib");
    assert!(
        Command::new("cargo")
            .current_dir(&app)
            .args(["generate-lockfile", "--offline"])
            .status()
            .expect("generate transitive lockfile")
            .success()
    );
    assert_eq!(
        compatibility_fallback(&app, &sha1, &app.join("target"), Path::new("cargo"))
            .expect("transitive external dep check"),
        Some(ParallelFallbackReason::ExternalPathDependency)
    );
    // Optional external path dependency enabled only under `--all-features` triggers ExternalPathDependency.
    let opt_app = dir.path().join("opt-app");
    fs::create_dir_all(opt_app.join("src")).expect("opt app src");
    fs::write(
        opt_app.join("Cargo.toml"),
        concat!(
            "[package]\nname = \"opt-app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            "[features]\nextra = [\"dep:ext\"]\n",
            "[dependencies]\next = { path = \"../external-dep\", optional = true }\n",
        ),
    )
    .expect("opt app cargo");
    fs::write(opt_app.join("src/lib.rs"), "pub fn ok() {}\n").expect("opt app lib");
    assert!(
        Command::new("cargo")
            .current_dir(&opt_app)
            .args(["generate-lockfile", "--offline"])
            .status()
            .expect("generate opt lockfile")
            .success()
    );
    assert_eq!(
        compatibility_fallback(&opt_app, &sha1, &opt_app.join("target"), Path::new("cargo"))
            .expect("optional external dep check"),
        Some(ParallelFallbackReason::ExternalPathDependency)
    );
    // Ancestor `.cargo/config.toml` above `source_root` triggers `AncestorCargoConfig`.
    let ancestor_parent = dir.path().join("with-ancestor");
    let nested_repo = ancestor_parent.join("repo");
    fs::create_dir_all(ancestor_parent.join(".cargo")).expect("ancestor .cargo");
    fs::write(
        ancestor_parent.join(".cargo/config.toml"),
        "[build]\njobs = 1\n",
    )
    .expect("ancestor config");
    fs::create_dir_all(nested_repo.join("src")).expect("nested src");
    assert_eq!(
        compatibility_fallback(
            &nested_repo,
            &sha1,
            &nested_repo.join("target"),
            Path::new("cargo")
        )
        .expect("ancestor check"),
        Some(ParallelFallbackReason::AncestorCargoConfig)
    );
}

/// Git object-format tree hash length exercised by `compatibility_fallback_property`.
#[derive(Clone, Copy)]
pub(super) enum TreeHashKind {
    /// 40-hex SHA-1 tree object ID.
    Sha1,
    /// 64-hex SHA-256 tree object ID.
    Sha256,
}

/// Generated property case for `compatibility_fallback`.
#[derive(Clone, Copy)]
pub(super) struct CompatibilityPropertyCase {
    /// Git tree object-format kind.
    pub hash_kind: TreeHashKind,
    /// Whether to place an absolute symlink inside the workspace.
    pub with_abs_symlink: bool,
    /// Whether to place `.cargo/config` in the parent directory above the workspace.
    pub with_ancestor_cfg: bool,
    /// Whether to create `.rti-equivalents.toml` inside the workspace.
    pub with_policy: bool,
}

/// Property check for `compatibility_fallback` across generated tree OIDs, symlinks, policies, and configs.
pub(super) fn compatibility_fallback_property(dir_name: &str, case: CompatibilityPropertyCase) {
    let dir = tempfile::tempdir().expect("prop fallback dir");
    let parent = dir.path().join("parent");
    let repo = parent.join(dir_name);
    fs::create_dir_all(repo.join("src")).expect("repo src");
    fs::write(repo.join("src/lib.rs"), "pub fn ok() {}\n").expect("repo lib");
    if case.with_ancestor_cfg {
        fs::create_dir_all(parent.join(".cargo")).expect("parent .cargo");
        fs::write(parent.join(".cargo/config"), "[build]\n").expect("ancestor legacy config");
    }
    if case.with_policy {
        fs::write(repo.join(".rti-equivalents.toml"), "equivalent = []\n").expect("policy");
    }
    if case.with_abs_symlink {
        let canon = repo.canonicalize().expect("canon repo");
        symlink(canon.join("src/lib.rs"), repo.join("abs_link.rs")).expect("abs symlink");
    }
    let tree = GitTreeId::try_new(match case.hash_kind {
        TreeHashKind::Sha256 => "c".repeat(64),
        TreeHashKind::Sha1 => "d".repeat(40),
    })
    .expect("valid tree id");
    let observed = compatibility_fallback(&repo, &tree, &repo.join("target"), Path::new("cargo"))
        .expect("compatibility check");
    let expected = if case.with_ancestor_cfg {
        Some(ParallelFallbackReason::AncestorCargoConfig)
    } else if case.with_abs_symlink {
        Some(ParallelFallbackReason::WorkspaceSymlink)
    } else if matches!(case.hash_kind, TreeHashKind::Sha256) && case.with_policy {
        Some(ParallelFallbackReason::Sha256EquivalencePolicy)
    } else {
        None
    };
    assert_eq!(observed, expected);
}

#[test]
#[ignore = "invoked in a subprocess by isolated-descendant grace forwarding tests"]
fn assert_leader_forwards_sigterm_to_isolated_descendant() {
    use crate::checkout::arm_interrupts;
    use core::sync::atomic::Ordering;
    use core::time::Duration;
    use rustix::io::retry_on_intr;
    use rustix::process::{Pid, Signal, kill_process_group};
    use std::env;
    use std::os::unix::process::CommandExt as _;
    use std::path::PathBuf;
    use std::thread;
    use std::time::Instant;

    let ready = PathBuf::from(env::var_os("RTI_TEST_READY_FILE").expect("ready env"));
    let desc_file = PathBuf::from(env::var_os("RTI_TEST_DESC_PID_FILE").expect("desc env"));
    let forwarded = PathBuf::from(env::var_os("RTI_TEST_FORWARDED_FILE").expect("forwarded env"));
    let latched = arm_interrupts().expect("arm interrupts");
    let mut desc = Command::new("/bin/sh")
        .args(["-c", "sleep 30"])
        .process_group(0)
        .spawn()
        .expect("spawn isolated descendant");
    let tmp = desc_file.with_extension("tmp");
    fs::write(&tmp, desc.id().to_string()).expect("write desc pid");
    fs::rename(&tmp, &desc_file).expect("rename desc pid");
    fs::write(&ready, b"ready").expect("write ready");
    let started = Instant::now();
    while !latched.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(10) {
        thread::sleep(Duration::from_millis(5));
    }
    let received = latched.load(Ordering::Acquire);
    if received {
        thread::sleep(Duration::from_millis(40));
    }
    let _killed = retry_on_intr(|| kill_process_group(Pid::from_child(&desc), Signal::KILL));
    let _reaped = desc.wait();
    assert!(received, "leader must receive SIGTERM before forwarding");
    fs::write(&forwarded, b"forwarded").expect("write forwarded marker");
}
