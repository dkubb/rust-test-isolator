//! Drive public policy checks against controlled Cargo JSON in a real temporary checkout.

use super::alloc::sync::Arc;
use super::{EquivalentError, baseline, baseline_with_interrupt, check, check_with_interrupt};
use crate::SourceSubstitution;
use crate::mutation::{Candidate, Challenge};
use crate::test_support::write_test_executable;
use core::error::Error;
use core::sync::atomic::AtomicBool;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Test helper error type.
pub(super) type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Return an error when a test condition fails without panicking inside a `Result`-returning test.
pub(super) fn ensure(condition: bool, message: impl Into<Box<dyn Error>>) -> TestResult {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

const ORIGINAL: &str = "prefix abc suffix";
const EDIT_START: usize = 7;

/// Replace one hex digit of `source_blob` at `offset` while keeping its exact digest length.
pub(super) fn stale_source_blob(document: &str, offset: usize) -> TestResult<String> {
    let Some((prefix, rest)) = document.split_once("source_blob='") else {
        return Err("missing source_blob in policy document".into());
    };
    let Some((head, after)) = rest.split_at_checked(offset) else {
        return Err("source_blob shorter than offset".into());
    };
    let Some((digit, tail)) = after.split_at_checked(1) else {
        return Err("source_blob missing digit at offset".into());
    };
    let flipped = if digit == "0" { "1" } else { "0" };
    Ok(format!("{prefix}source_blob='{head}{flipped}{tail}"))
}

/// Drive the reference Git implementation against the fixture repository.
fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CEILING_DIRECTORIES")
        .current_dir(root);
    command
}

/// Run one existing public policy witness from a process bound to a different Git repository.
pub(super) fn redirected(test: &str, variables: &[&str]) -> TestResult {
    use std::env::current_exe;

    let other = tempfile::tempdir()?;
    ensure(
        git(other.path())
            .args(["init", "--quiet", "--bare", "--object-format=sha1"])
            .status()?
            .success(),
        "could not initialize SHA-1 caller",
    )?;
    let mut command = Command::new(current_exe()?);
    for variable in variables {
        let path = if *variable == "GIT_OBJECT_DIRECTORY" {
            other.path().join("absent-objects")
        } else {
            other.path().to_owned()
        };
        command.env(variable, path);
    }
    let output = command
        .args(["--exact", test, "--test-threads=1"])
        .output()?;
    let observed = String::from_utf8(output.stdout)?;
    ensure(
        output.status.success()
            && observed
                .lines()
                .any(|line| line == format!("test {test} ... ok")),
        format!("{variables:?}: {observed}"),
    )?;
    Ok(())
}

/// A checkout, a controlled Cargo command, and an actual candidate for its source.
pub(super) struct Trial {
    root: tempfile::TempDir,
    command: PathBuf,
    challenge: Challenge,
}

impl Trial {
    pub(super) fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let path = root.path();
        ensure(
            git(path)
                .args(["init", "--quiet", "--object-format=sha256"])
                .status()?
                .success(),
            "could not initialize SHA-256 fixture",
        )?;
        fs::create_dir_all(path.join("src"))?;
        fs::create_dir_all(path.join("evidence"))?;
        fs::write(path.join("Cargo.toml"), "[package]\nname = 'subject'\n")?;
        fs::write(path.join("src/lib.rs"), ORIGINAL)?;
        let git = git(path)
            .args(["hash-object", "--no-filters", "--", "src/lib.rs"])
            .output()?;
        let blob = String::from_utf8(git.stdout)?;
        let config = format!(
            "[[equivalent]]\nid='M1'\nfile='src/lib.rs'\nsource_blob='{}'\nstart={EDIT_START}\noriginal='abc'\nreplacement='aXc'\njustification='approved fixture substitution'\nlint='clippy::bool_comparison'\n",
            blob.trim_end()
        );
        fs::write(path.join(".rti-equivalents.toml"), config)?;
        let command = path.join("cargo-fixture");
        write_test_executable(
            &command,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > arguments\nprintf '%s' \"$DYLINT_RUSTFLAGS\" > dylint_flags\ncat messages\nexit \"$(cat code)\"\n",
        )?;
        let end: usize = 10;
        let challenge = serde_json::from_value(json!({
            "candidate":{"id":"M1","file":"src/lib.rs","start":EDIT_START,"end":end,"package":"subject","original":"abc","replacement":"aXc","campaign":"rust","function":"f"},
            "target_name":"subject","target_kind":"lib","unit_prefixes":[],"property_prefixes":[]
        }))?;
        Ok(Self {
            root,
            command,
            challenge,
        })
    }
    pub(super) const fn candidate(&self) -> &Candidate {
        &self.challenge.candidate
    }
    pub(super) fn root(&self) -> &Path {
        self.root.path()
    }
    pub(super) fn artifact(&self) -> Value {
        json!({"reason":"compiler-artifact","package_id":"subject-id","manifest_path":self.root().join("Cargo.toml"),"target":{"name":"subject","kind":["lib"]}})
    }
    pub(super) fn diagnostic(&self) -> Value {
        json!({"reason":"compiler-message","package_id":"subject-id","manifest_path":self.root().join("Cargo.toml"),
            "target":{"name":"subject","kind":["lib"]},"message":{"level":"error","code":{"code":"clippy::bool_comparison"},
              "spans":[{"is_primary":true,"expansion":null,"file_name":"src/lib.rs","byte_start":8,"byte_end":9}]}})
    }
    pub(super) fn reply(&self, records: &[Value], exit: i32, success: bool) -> TestResult {
        let mut lines = records.iter().map(Value::to_string).collect::<Vec<_>>();
        lines.push(json!({"reason":"build-finished","success":success}).to_string());
        fs::write(self.root().join("messages"), lines.join("\n"))?;
        fs::write(self.root().join("code"), exit.to_string())?;
        Ok(())
    }
    pub(super) fn baseline(&self) -> Result<(), EquivalentError> {
        baseline(
            self.root(),
            &self.command,
            &self.root().join("evidence"),
            &self.challenge,
        )
    }
    pub(super) fn baseline_with_interrupt(
        &self,
        interrupted: &AtomicBool,
    ) -> Result<(), EquivalentError> {
        baseline_with_interrupt(
            self.root(),
            &self.command,
            &self.root().join("evidence"),
            &self.challenge,
            interrupted,
        )
    }
    pub(super) fn prepare(&self) -> TestResult {
        self.reply(&[self.artifact()], 0, true)?;
        self.baseline()?;
        fs::write(self.root().join("src/lib.rs"), "prefix aXc suffix")?;
        Ok(())
    }
    /// Set up a member whose lib.rs can also be named relative to the workspace root.
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    pub(super) fn member_diagnostic(&self) -> TestResult<Value> {
        let manifest = self.root().join("src/Cargo.toml");
        fs::copy(self.root().join("Cargo.toml"), &manifest)?;
        let mut artifact = self.artifact();
        artifact["manifest_path"] = json!(manifest);
        self.reply(&[artifact], 0, true)?;
        self.baseline()?;
        fs::write(self.root().join("src/lib.rs"), "prefix aXc suffix")?;
        let mut diagnostic = self.diagnostic();
        diagnostic["manifest_path"] = json!(manifest);
        diagnostic["message"]["spans"][0]["file_name"] = json!("lib.rs");
        Ok(diagnostic)
    }

    /// Exercise the configured Dylint driver with the same manifest and exact target.
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    pub(super) fn dylint_flags(&self, rule: &str) -> TestResult<String> {
        let path = self.root().join(".rti-equivalents.toml");
        let config = fs::read_to_string(&path)?.replace("clippy::bool_comparison", rule);
        fs::write(path, format!("{config}dylint_library='rule.dylib'\n"))?;
        fs::write(self.root().join("rule.dylib"), "fixture lint library")?;
        self.reply(&[self.artifact()], 0, true)?;
        self.baseline()?;
        let observed = fs::read_to_string(self.root().join("dylint_flags"))?;
        ensure(
            self.receipt()?["configuration"]["dylint_rustflags"] == observed,
            "recorded dylint_rustflags disagreed with observed flags",
        )?;
        Ok(observed)
    }

    /// Set the reviewed and actual replacement text for a single source.
    pub(super) fn substitute(&mut self, replacement: &str) -> TestResult {
        let current = &self.challenge.candidate.substitution;
        if replacement != current.original() {
            self.challenge.candidate.substitution = Arc::new(SourceSubstitution::try_new(
                *current.span(),
                current.original().clone(),
                replacement.to_owned(),
            )?);
        }
        let policy = self.root().join(".rti-equivalents.toml");
        let document = fs::read_to_string(&policy)?
            .replace("replacement='aXc'", &format!("replacement='{replacement}'"));
        fs::write(policy, document)?;
        Ok(())
    }

    /// Change both the asserted original and its claim while leaving the actual source in place.
    pub(super) fn claim_original(&mut self, original: &str) -> TestResult {
        let current = &self.challenge.candidate.substitution;
        let previous = current.original().clone();
        let policy = self.root().join(".rti-equivalents.toml");
        let document = fs::read_to_string(&policy)?.replace(
            &format!("original='{previous}'"),
            &format!("original='{original}'"),
        );
        fs::write(policy, document)?;
        self.challenge.candidate.substitution = Arc::new(SourceSubstitution::try_new(
            *current.span(),
            original.to_owned(),
            current.replacement().clone(),
        )?);
        Ok(())
    }

    pub(super) fn delete_middle(&mut self) -> TestResult {
        self.substitute("ac")?;
        self.reply(&[self.artifact()], 0, true)?;
        self.baseline()?;
        fs::write(self.root().join("src/lib.rs"), "prefix ac suffix")?;
        Ok(())
    }
    pub(super) fn check(&self) -> Result<Option<Value>, EquivalentError> {
        check(
            self.root(),
            &self.command,
            &self.root().join("evidence"),
            &self.challenge,
        )
    }
    pub(super) fn check_with_interrupt(
        &self,
        interrupted: &AtomicBool,
    ) -> Result<Option<Value>, EquivalentError> {
        check_with_interrupt(
            self.root(),
            &self.command,
            &self.root().join("evidence"),
            &self.challenge,
            interrupted,
        )
    }
    pub(super) fn receipt(&self) -> TestResult<Value> {
        Ok(serde_json::from_slice(&fs::read(
            self.root().join("evidence/M1.policy-original.json"),
        )?)?)
    }
    pub(super) fn replace_command(&self, script: &str) -> TestResult {
        write_test_executable(&self.command, script)?;
        Ok(())
    }
}

/// Environment variable passing the child Cargo PID file path to public `SIGTERM` probes.
const CARGO_PID_ENV: &str = "RTI_EQUIV_PUBLIC_CARGO_PID_FILE";

/// Spawn one ignored public-API probe in its own process group, send `SIGTERM` to that group once
/// the fake Cargo child writes its PID file, and assert both caller and Cargo terminate promptly.
pub(super) fn assert_public_sigterm_terminates_cargo(probe: &str) -> TestResult {
    use core::time::Duration;
    use rustix::io::Errno;
    use rustix::process::{Pid, Signal, kill_process, kill_process_group, test_kill_process};
    use std::env::current_exe;
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;
    use std::thread;
    use std::time::Instant;

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("cargo.pid");
    let mut child = Command::new(current_exe()?)
        .process_group(0)
        .env(CARGO_PID_ENV, &pid_file)
        .args(["--exact", probe, "--ignored", "--test-threads=1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let wait_ready = Instant::now();
    while !pid_file.exists() && wait_ready.elapsed() < Duration::from_secs(4) {
        thread::sleep(Duration::from_millis(5));
    }
    if !pid_file.exists() {
        let _killed = child.kill();
        let _reaped = child.wait();
        return Err("probe did not spawn fake Cargo before timeout".into());
    }
    let cargo_pid = Pid::from_raw(fs::read_to_string(&pid_file)?.trim().parse::<i32>()?)
        .ok_or("non-positive fake Cargo PID")?;
    let pgid = Pid::from_raw(i32::try_from(child.id())?).ok_or("non-positive probe PGID")?;
    kill_process_group(pgid, Signal::TERM)?;
    let _status = child.wait()?;
    let wait_gone = Instant::now();
    while test_kill_process(cargo_pid) != Err(Errno::SRCH)
        && wait_gone.elapsed() < Duration::from_secs(2)
    {
        thread::sleep(Duration::from_millis(10));
    }
    let still_alive = test_kill_process(cargo_pid) != Err(Errno::SRCH);
    if still_alive {
        let _killed = kill_process(cargo_pid, Signal::KILL);
        return Err(
            "public equivalent API orphaned fake Cargo outside caller process group".into(),
        );
    }
    Ok(())
}

#[test]
#[ignore = "invoked in a subprocess by public baseline SIGTERM tests"]
#[expect(
    clippy::expect_used,
    reason = "controlled subprocess probe must configure fixture and read env path"
)]
fn probe_public_baseline_inherits_caller_process_group() {
    use std::env;

    let pid_file = env::var(CARGO_PID_ENV).expect("cargo pid file env");
    let trial = Trial::new().expect("trial");
    trial
        .replace_command(&format!(
            "#!/bin/sh\nprintf '%s' \"$$\" > '{pid_file}.tmp' && mv '{pid_file}.tmp' '{pid_file}'\nexec sleep 30\n"
        ))
        .expect("replace cargo");
    let _outcome = trial.baseline();
}

#[test]
#[ignore = "invoked in a subprocess by public check SIGTERM tests"]
#[expect(
    clippy::expect_used,
    reason = "controlled subprocess probe must configure fixture and read env path"
)]
fn probe_public_check_inherits_caller_process_group() {
    use std::env;

    let pid_file = env::var(CARGO_PID_ENV).expect("cargo pid file env");
    let trial = Trial::new().expect("trial");
    trial.prepare().expect("prepare baseline and mutation");
    trial
        .replace_command(&format!(
            "#!/bin/sh\nprintf '%s' \"$$\" > '{pid_file}.tmp' && mv '{pid_file}.tmp' '{pid_file}'\nexec sleep 30\n"
        ))
        .expect("replace cargo");
    let _outcome = trial.check();
}
