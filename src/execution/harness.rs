//! Build each selected Cargo test target and execute exact libtest names.

use super::compiler::type_rejection;
use super::{Campaign, Challenge, ExecutionError, diagnostic, receipt};
use crate::checkout::CheckoutError;
use crate::coverage::{
    bin_exe_env, build_script_env, build_script_linked_paths, package_cargo_env,
};
use crate::mutation::{ExternalSuiteScope, MutantId};
use crate::selection::{TestName, TestNameError, TestPrefix};
use crate::workspace::{ExternalTestTarget, TargetKind, TargetName};
use crate::{CheckEvidence, Journal, JournalEvent, PropertyOutcome, SuiteClass, UnitOutcome};
use crate::{artifacts, checkout, equivalent};
use core::convert::Infallible;
use core::num::NonZeroU64;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use rustix::io::{Errno, retry_on_intr};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::Instant;

/// Default per-test timeout (seconds) when evaluating a mutated test executable.
const DEFAULT_TEST_TIMEOUT_SECS: NonZeroU64 = NonZeroU64::new(10).expect("10 > 0");
/// Campaign-wide exclusive lockfile serializing libtest execution across parallel workers.
const SUITE_EXEC_LOCK: &str = "suite-exec.lock";

/// Whether mutant test suite execution runs directly or serialized via the campaign lock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SuiteExecution {
    /// Execute suites immediately without cross-worker locking (serial `--jobs 1` mode).
    Direct,
    /// Hold the campaign-wide `suite-exec.lock` around test execution (parallel workers).
    Serialized,
}

/// Dispatch mode for [`check`], eliminating boolean blindness across baseline and mutant phases.
#[derive(Clone, Copy, Debug)]
pub(super) enum CheckMode<'challenge> {
    /// Build and run original tests in the live checkout and persist `{id}.scope.json`.
    FullBaseline,
    /// Build and evaluate one applied mutant, serializing libtest execution when requested.
    Mutant {
        /// Active challenge being evaluated.
        item: &'challenge Challenge,
        /// Whether libtest execution must hold `suite-exec.lock`.
        suites: SuiteExecution,
    },
    /// Verify the unmutated worker clone matches `{id}.scope.json` and passes scoped baseline tests.
    WorkerBaseline,
}

/// Failure running an interruptible, process-group-isolated subprocess.
#[derive(Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the execution facade"
)]
pub(crate) enum SubprocessError {
    /// An outer termination signal (`SIGTERM`/`SIGINT`) arrived.
    Interrupted,
    /// Spawning, polling, reaping, or reading captured output failed.
    Io(io::Error),
}

/// Convert a [`SubprocessError`] into an [`ExecutionError`].
fn map_subprocess_error(err: SubprocessError) -> ExecutionError {
    match err {
        SubprocessError::Interrupted => ExecutionError::Checkout(CheckoutError::Interrupted),
        SubprocessError::Io(io_err) => ExecutionError::Io(io_err),
    }
}

/// Acquire the campaign-wide exclusive lock serializing libtest execution across parallel workers,
/// polling `interrupted` so `SIGTERM` never stalls on a contended `flock(2)`.
fn acquire_suite_lock_with_interrupt(
    output: &Path,
    interrupted: &AtomicBool,
) -> Result<File, ExecutionError> {
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(output.join(SUITE_EXEC_LOCK))?;
    loop {
        if interrupted.load(Ordering::Acquire) {
            return Err(ExecutionError::Checkout(CheckoutError::Interrupted));
        }
        match lock_file.try_lock() {
            Ok(()) => return Ok(lock_file),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(5)),
            Err(TryLockError::Error(err)) => return Err(ExecutionError::Io(err)),
        }
    }
}

/// Acquire the campaign-wide exclusive lock serializing libtest execution across parallel workers.
fn acquire_suite_lock(output: &Path) -> Result<File, ExecutionError> {
    let interrupted = checkout::arm_interrupts()?;
    acquire_suite_lock_with_interrupt(output, interrupted)
}

/// Conventional exit status for a libtest assertion failure.
const FAILED_TEST: i32 = 101;
/// Platform environment variable controlling dynamic library lookup for test executables.
#[cfg(target_os = "macos")]
const DYNAMIC_LIBRARY_PATH: &str = "DYLD_FALLBACK_LIBRARY_PATH";
/// Platform environment variable controlling dynamic library lookup for test executables.
#[cfg(not(target_os = "macos"))]
const DYNAMIC_LIBRARY_PATH: &str = "LD_LIBRARY_PATH";

/// Exact test names captured from the selected Cargo executable(s).
#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct Names {
    /// Boundary unit tests belonging to the selected owners.
    unit: BTreeSet<TestName>,
    /// Property tests belonging to the selected owners.
    property: BTreeSet<TestName>,
    /// Optional external `[[test]]` target owning `unit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit_target: Option<ExternalTestTarget>,
    /// Optional external `[[test]]` target owning `property`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    property_target: Option<ExternalTestTarget>,
}

/// Which Cargo test target is compiled for a baseline or mutant check.
#[derive(Clone, Copy)]
enum BuildTarget<'target> {
    /// Standalone external `[[test]]` binary (`unit` or `property`).
    ExternalTest(ExternalTestTarget),
    /// Library or binary target's built-in unit test harness (`--lib` or `--bin`).
    Production(TargetKind, &'target TargetName),
}

/// Attributable failure cause recorded when a mutant test suite kills a mutant.
#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SuiteFailure {
    /// A libtest test exited with a failing assertion.
    AssertionFailed {
        /// Exact failing test name.
        test: TestName,
    },
    /// A libtest test exceeded its wall-clock timeout budget.
    TimedOut {
        /// Positive wall-clock timeout limit in seconds.
        limit_secs: NonZeroU64,
        /// Exact test name that timed out.
        test: TestName,
    },
}

/// Observed results of executing one suite until its first kill.
#[derive(Debug, Serialize)]
struct Suite {
    /// Exact names that actually executed.
    tests_run: Vec<TestName>,
    /// First attributable failing test, when present.
    failure: Option<SuiteFailure>,
}

/// Outcomes of building one selected test artifact.
/// Fully qualified test executable and the owning package's runtime directory.
struct Binary {
    /// Cargo's exact selected artifact path.
    path: PathBuf,
    /// Working directory Cargo uses when running this target's tests.
    package: PathBuf,
    /// Dynamic-library search path matching Cargo's test runtime environment.
    library_path: OsString,
    /// Cargo package, build-script, and binary executable environment variables.
    cargo_env: Vec<(String, String)>,
}

impl Binary {
    /// Resolve Cargo's dynamic-library search path and runtime environment for a freshly built test executable.
    fn new(
        root: &Path,
        path: PathBuf,
        manifest_path: &Path,
        package_name: &str,
        package_id: Option<&PackageId>,
        records: &[Value],
    ) -> Result<Self, ExecutionError> {
        let package = manifest_path
            .parent()
            .ok_or(ExecutionError::ManifestHasNoParent)?
            .to_owned();
        let target_dir =
            env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
        let linked_paths = build_script_linked_paths(records, &target_dir);
        let rustc = env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
        let library_path = dynamic_library_path(
            root,
            &path,
            &rustc,
            &linked_paths,
            env::var_os(DYNAMIC_LIBRARY_PATH).as_deref(),
        )?;
        let mut cargo_env = package_cargo_env(None, package_name, manifest_path, &package);
        cargo_env.extend(build_script_env(records, package_id));
        cargo_env.extend(bin_exe_env(records, package_id));
        Ok(Self {
            path,
            package,
            library_path,
            cargo_env,
        })
    }

    /// Create a child process with Cargo's package-relative working directory and runtime environment.
    fn command(&self) -> Command {
        let mut command = Command::new(&self.path);
        command
            .current_dir(&self.package)
            .env(DYNAMIC_LIBRARY_PATH, &self.library_path)
            .env("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1")
            .env_remove("RUST_TEST_NOCAPTURE");
        for entry in &self.cargo_env {
            command.env(&entry.0, &entry.1);
        }
        command
    }
}

/// Build the Cargo-equivalent dynamic library search path for a compiled test binary.
fn dynamic_library_path(
    root: &Path,
    binary: &Path,
    rustc: &OsStr,
    extra_linked_paths: &[PathBuf],
    existing: Option<&OsStr>,
) -> Result<OsString, ExecutionError> {
    let output = Command::new(rustc)
        .current_dir(root)
        .args(["--print", "target-libdir", "--print", "sysroot"])
        .output()?;
    if !output.status.success() {
        return Err(ExecutionError::RustcLibraryDirsFailed {
            diagnostic: diagnostic(&output),
        });
    }
    let text = str::from_utf8(&output.stdout)?;
    let mut lines = text.lines();
    let target_libdir = lines
        .next()
        .filter(|line| !line.is_empty())
        .ok_or(ExecutionError::EmptyTargetLibdir)?;
    let sysroot = lines
        .next()
        .filter(|line| !line.is_empty())
        .ok_or(ExecutionError::EmptySysroot)?;
    let mut paths = Vec::new();
    if let Some(deps) = binary.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        paths.push(deps.to_path_buf());
        if let Some(profile_dir) = deps.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            paths.push(profile_dir.to_path_buf());
        }
    }
    paths.extend(extra_linked_paths.iter().cloned());
    paths.push(PathBuf::from(target_libdir));
    paths.push(Path::new(sysroot).join("lib"));
    if let Some(inherited) = existing {
        paths.extend(env::split_paths(inherited));
    }
    Ok(env::join_paths(paths)?)
}

/// Build result carrying either the test artifact or compiler evidence.
enum Build {
    /// Path to the freshly resolved test executable.
    Ready(Binary),
    /// Located type errors introduced by this mutation.
    Rejected(Value),
}

/// Build policies for the clean original and the attribution runs.
#[derive(Clone, Copy)]
enum Mode {
    /// Compile the original with the project's full lint policy.
    StrictOriginal,
    /// Compile the original with the same lint cap used to attribute test outcomes.
    TestOriginal,
    /// Compile an applied mutant while allowing only located type rejections.
    TestMutant,
}

/// Non-empty Cargo package specification ID reported by `cargo pkgid`.
#[verin::domain(non_empty)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PackageId(String);

/// Failure decoding an optional Cargo artifact `package_id` field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the execution facade"
)]
pub(crate) enum ArtifactPackageIdError {
    /// String `package_id` failed domain validation (for example empty string).
    Invalid(PackageIdError),
    /// Present `package_id` JSON field was neither `null` nor a string.
    NonString,
}

/// Parse an optional Cargo `package_id` JSON field, failing closed on empty or non-string values.
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the execution facade"
)]
#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow JSON value without ref patterns"
)]
pub(crate) fn parse_optional_package_id(
    record: &Value,
) -> Result<Option<PackageId>, ArtifactPackageIdError> {
    match record.get("package_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => PackageId::try_new(raw.clone())
            .map(Some)
            .map_err(ArtifactPackageIdError::Invalid),
        Some(_) => Err(ArtifactPackageIdError::NonString),
    }
}

/// Ask Cargo which opaque package identity it selected for this exact package specification.
pub(super) fn package_id(
    root: &Path,
    cargo: &Path,
    package: &str,
) -> Result<PackageId, ExecutionError> {
    let output = Command::new(cargo)
        .current_dir(root)
        .args(["pkgid", "--locked", "-p", package])
        .output()?;
    if !output.status.success() {
        return Err(ExecutionError::PackageResolveFailed {
            package: package.to_owned(),
            diagnostic: diagnostic(&output),
        });
    }
    let id = str::from_utf8(&output.stdout)?.trim_end();
    PackageId::try_new(id.to_owned()).map_err(|source| ExecutionError::EmptyPackageId { source })
}

/// Record a Cargo invocation and read its structured diagnostics and build artifacts using an
/// explicit outer-interruption latch.
fn run_build_with_interrupt(
    command: &mut Command,
    journal: &Journal,
    id: Option<&MutantId>,
    interrupted: &AtomicBool,
) -> Result<(Output, Vec<Value>), ExecutionError> {
    let args = command
        .get_args()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>();
    journal.record(&JournalEvent::activity(
        "test_build_started",
        id,
        json!({"executable":"cargo","arguments":args}),
    )?)?;
    let output = output_checked(command, interrupted).map_err(map_subprocess_error)?;
    let records: Vec<Value> = serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter()
        .collect::<Result<_, _>>()?;
    Ok((output, records))
}

/// Record a Cargo invocation and read its structured diagnostics and build artifacts.
fn run_build(
    command: &mut Command,
    journal: &Journal,
    id: Option<&MutantId>,
) -> Result<(Output, Vec<Value>), ExecutionError> {
    let interrupted = checkout::arm_interrupts()?;
    run_build_with_interrupt(command, journal, id, interrupted)
}

/// Merge inherited Cargo rustflags with additional flags using `CARGO_ENCODED_RUSTFLAGS` (`0x1f`) framing.
fn encoded_rustflags(extra: &[&str]) -> OsString {
    const SEP: &str = "\x1f";
    let mut parts: Vec<String> = env::var("CARGO_ENCODED_RUSTFLAGS").map_or_else(
        |_missing| {
            env::var("RUSTFLAGS").map_or_else(
                |_unset| Vec::new(),
                |plain| plain.split_whitespace().map(str::to_owned).collect(),
            )
        },
        |encoded| {
            if encoded.is_empty() {
                Vec::new()
            } else {
                encoded.split(SEP).map(str::to_owned).collect()
            }
        },
    );
    parts.extend(extra.iter().map(|flag| (*flag).to_owned()));
    OsString::from(parts.join(SEP))
}

/// Configure Cargo arguments and lint-capping flags for one production or external test target build.
fn prepare_build_command<'target>(
    root: &Path,
    cargo: &Path,
    package: &str,
    target: BuildTarget<'target>,
    mode: Mode,
) -> (Command, &'target str, &'static str) {
    let mut command = Command::new(cargo);
    command.current_dir(root);
    match mode {
        Mode::StrictOriginal => command.args(["test", "--no-run"]),
        Mode::TestOriginal | Mode::TestMutant => command.args(["rustc", "--profile", "test"]),
    };
    command.args([
        "--locked",
        "--all-features",
        "-p",
        package,
        "--message-format=json",
    ]);
    let (target_name, expected_kind) = match target {
        BuildTarget::ExternalTest(ext_target) => {
            let test_name = ext_target.cargo_test_name();
            command.args(["--test", test_name]);
            (test_name, "test")
        }
        BuildTarget::Production(TargetKind::Bin, name) => {
            command.args(["--bin", name.as_inner()]);
            (name.as_inner().as_str(), TargetKind::Bin.as_str())
        }
        BuildTarget::Production(kind, name) => {
            command.arg("--lib");
            (name.as_inner().as_str(), kind.as_str())
        }
    };
    if !matches!(mode, Mode::StrictOriginal) {
        if matches!(target, BuildTarget::ExternalTest(_)) {
            // Flags after `--` only reach the external `[[test]]` crate, not the mutated library
            // dependency; pass `--cap-lints allow` via `CARGO_ENCODED_RUSTFLAGS` so workspace
            // `[lints.rust]` (such as `unused = "deny"`) does not reject mutated library code.
            command.env_remove("RUSTFLAGS").env(
                "CARGO_ENCODED_RUSTFLAGS",
                encoded_rustflags(&["--cap-lints", "allow"]),
            );
        } else {
            command.args(["--", "--cap-lints", "allow"]);
        }
    }
    (command, target_name, expected_kind)
}

/// Extract human-readable compiler diagnostics from a failed Cargo JSON build,
/// omitting raw `compiler-artifact` and build-lifecycle JSON records.
fn build_diagnostic(output: &Output, records: &[Value]) -> String {
    let mut parts = Vec::new();
    for record in records {
        if record.get("reason").and_then(Value::as_str) == Some("compiler-message")
            && let Some(rendered) = record.pointer("/message/rendered").and_then(Value::as_str)
        {
            let text = rendered.trim();
            if !text.is_empty() {
                parts.push(text.to_owned());
            }
        }
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr_trimmed = stderr.trim();
    if !stderr_trimmed.is_empty() {
        parts.push(stderr_trimmed.to_owned());
    }
    if parts.is_empty() {
        diagnostic(output)
    } else {
        parts.join("\n")
    }
}

/// Locate the unique compiled test executable artifact for a Cargo build.
fn extract_binary(
    root: &Path,
    item: &Challenge,
    target_name: &str,
    expected_kind: &str,
    records: &[Value],
) -> Result<Binary, ExecutionError> {
    let mut artifacts = records.iter().filter_map(|record| {
        (record.get("reason").and_then(Value::as_str) == Some("compiler-artifact")
            && record.pointer("/profile/test").and_then(Value::as_bool) == Some(true)
            && record.pointer("/target/name").and_then(Value::as_str) == Some(target_name)
            && record
                .pointer("/target/kind")
                .and_then(Value::as_array)
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == expected_kind)))
        .then(|| {
            record
                .get("executable")
                .and_then(Value::as_str)
                .map(|executable| (record, executable))
        })
        .flatten()
    });
    let (artifact, executable) = artifacts
        .next()
        .ok_or(ExecutionError::MissingTestExecutable)?;
    if artifacts.next().is_some() {
        return Err(ExecutionError::AmbiguousTestArtifact {
            target: target_name.to_owned(),
        });
    }
    let path = PathBuf::from(executable);
    let manifest_path = Path::new(
        artifact
            .get("manifest_path")
            .and_then(Value::as_str)
            .ok_or(ExecutionError::MissingArtifactManifest)?,
    );
    let package_id = parse_optional_package_id(artifact).map_err(|err| match err {
        ArtifactPackageIdError::Invalid(source) => ExecutionError::EmptyPackageId { source },
        ArtifactPackageIdError::NonString => ExecutionError::InvalidArtifactPackageId,
    })?;
    Binary::new(
        root,
        path,
        manifest_path,
        item.candidate.package.as_inner(),
        package_id.as_ref(),
        records,
    )
}

/// Build policy for compiling an unmutated original Cargo target.
#[derive(Clone, Copy)]
enum OriginalBuildMode {
    /// Compile with the project's full lint policy.
    Strict,
    /// Compile with the same lint cap used to attribute mutant test outcomes.
    LintCapped,
}

/// Build an unmutated baseline Cargo target (strict or lint-capped).
fn build_original(
    root: &Path,
    cargo: &Path,
    item: &Challenge,
    target: BuildTarget<'_>,
    policy: OriginalBuildMode,
    journal: &Journal,
) -> Result<Binary, ExecutionError> {
    let mode = match policy {
        OriginalBuildMode::Strict => Mode::StrictOriginal,
        OriginalBuildMode::LintCapped => Mode::TestOriginal,
    };
    let (mut command, target_name, expected_kind) =
        prepare_build_command(root, cargo, item.candidate.package.as_inner(), target, mode);
    let (output, records) = run_build(&mut command, journal, None)?;
    if !output.status.success() {
        return Err(ExecutionError::TestBuildFailed {
            target: target_name.to_owned(),
            diagnostic: build_diagnostic(&output, &records),
        });
    }
    artifacts::validate_cached_targets(root, &records)?;
    extract_binary(root, item, target_name, expected_kind, &records)
}

/// Build the mutated Cargo target and attribute supported type errors.
fn build_mutant(
    root: &Path,
    cargo: &Path,
    item: &Challenge,
    target: BuildTarget<'_>,
    journal: &Journal,
) -> Result<Build, ExecutionError> {
    const SUCCESS_STATUS: i32 = 0;
    let (mut command, target_name, expected_kind) = prepare_build_command(
        root,
        cargo,
        item.candidate.package.as_inner(),
        target,
        Mode::TestMutant,
    );
    let id = Some(&item.candidate.id);
    let (output, records) = run_build(&mut command, journal, id)?;
    if !output.status.success() {
        let failure = || ExecutionError::TestBuildFailed {
            target: target_name.to_owned(),
            diagnostic: build_diagnostic(&output, &records),
        };
        if output.status.code().is_none() {
            return Err(failure());
        }
        let selected_package = || package_id(root, cargo, item.candidate.package.as_inner());
        if type_rejection(root, item, &records, selected_package)?.is_some() {
            // Remapped diagnostic names can alias a different workspace file. Require
            // the same edit to fail under the compiler's physical diagnostic paths.
            if matches!(target, BuildTarget::ExternalTest(_)) {
                command.env(
                    "CARGO_ENCODED_RUSTFLAGS",
                    encoded_rustflags(&[
                        "--cap-lints",
                        "allow",
                        "--remap-path-scope=macro,coverage,debuginfo,object",
                    ]),
                );
            } else {
                command.arg("--remap-path-scope=macro,coverage,debuginfo,object");
            }
            let (physical, diagnostics) = run_build(&mut command, journal, id)?;
            let confirmed = match physical.status.code() {
                None | Some(SUCCESS_STATUS) => None,
                Some(_) => type_rejection(root, item, &diagnostics, selected_package)?,
            };
            return confirmed
                .map(Build::Rejected)
                .ok_or(ExecutionError::UnconfirmedPhysicalTypeError);
        }
        return Err(failure());
    }
    Ok(Build::Ready(extract_binary(
        root,
        item,
        target_name,
        expected_kind,
        &records,
    )?))
}

/// List an artifact once using an explicit outer-interruption latch.
fn listing_with_interrupt(
    binary: &Binary,
    interrupted: &AtomicBool,
) -> Result<BTreeSet<TestName>, ExecutionError> {
    let mut command = binary.command();
    command.args(["--list", "--format", "terse"]);
    let list = output_checked(&mut command, interrupted).map_err(map_subprocess_error)?;
    if !list.status.success() {
        return Err(ExecutionError::TestListingFailed {
            diagnostic: diagnostic(&list),
        });
    }
    let text = String::from_utf8(list.stdout)?;
    let mut tests = BTreeSet::new();
    for row in text.lines() {
        let (name, kind) = row
            .rsplit_once(": ")
            .ok_or(ExecutionError::UnrecognizedLibtestListing)?;
        let test_name = TestName::try_new(name.to_owned()).map_err(|err| match err {
            TestNameError::Empty => ExecutionError::EmptyLibtestName,
            TestNameError::ValidTestPath(_) => ExecutionError::MalformedLibtestName {
                name: name.to_owned(),
            },
        })?;
        match kind {
            "test" => {
                if !tests.insert(test_name) {
                    return Err(ExecutionError::DuplicateLibtestName {
                        name: name.to_owned(),
                    });
                }
            }
            "benchmark" => {}
            _ => {
                return Err(ExecutionError::UnexpectedLibtestKind {
                    kind: kind.to_owned(),
                });
            }
        }
    }
    Ok(tests)
}

/// List an artifact once, even if many selected functions share the same target.
fn listing(binary: &Binary) -> Result<BTreeSet<TestName>, ExecutionError> {
    let interrupted = checkout::arm_interrupts()?;
    listing_with_interrupt(binary, interrupted)
}

/// Match exact leaf test names under any prefix in `prefixes`.
fn matching_names<'prefix>(
    list: &BTreeSet<TestName>,
    prefixes: impl IntoIterator<Item = &'prefix TestPrefix> + Copy,
) -> BTreeSet<TestName> {
    list.iter()
        .filter(|name| {
            name.normalized_parent().is_some_and(|parent| {
                prefixes
                    .into_iter()
                    .any(|prefix| prefix.without_trailing_colons() == parent)
            })
        })
        .cloned()
        .collect()
}

/// Separate libtest's final count summary from its output, which may include sample transcripts.
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the execution facade"
)]
pub(crate) fn result_body<'output>(text: &'output str, expected: &str) -> Option<&'output str> {
    let (body, summary) = text.trim_end().rsplit_once('\n')?;
    summary.starts_with(expected).then_some(body)
}

/// Per-test outcome token emitted by libtest's pretty output.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the execution facade"
)]
pub(crate) enum LibtestStatus {
    /// Test failed (`FAILED`).
    #[verin(wire = "FAILED")]
    Failed,
    /// Test passed (`ok`).
    #[verin(wire = "ok")]
    Ok,
}

impl LibtestStatus {
    /// Footer section heading emitted by libtest for this outcome.
    const fn heading(self) -> &'static str {
        match self {
            Self::Failed => "failures:",
            Self::Ok => "successes:",
        }
    }
}

/// Read the concluding list of names, or the result rows when there is no list.
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the execution facade"
)]
pub(crate) fn has_result(body: &str, name: &str, status: LibtestStatus) -> bool {
    let footer = body
        .trim_end()
        .rsplit_once("\n\n")
        .map_or(body, |(_, tail)| tail);
    let mut lines = footer.lines();
    if let Some(heading @ ("successes:" | "failures:")) = lines.next() {
        return heading == status.heading()
            && lines.any(|line| line.strip_prefix("    ") == Some(name));
    }
    let token = status.as_str();
    let normal = format!("test {name} ... {token}");
    let should_panic = format!("test {name} - should panic ... {token}");
    body.lines()
        .take_while(|line| !matches!(*line, "successes:" | "failures:"))
        .any(|line| line == normal || line == should_panic)
}

/// Require every selected test to pass on the original within the per-test timeout.
fn baseline_tests(binary: &Binary, names: &BTreeSet<TestName>) -> Result<(), ExecutionError> {
    baseline_tests_with_timeout(binary, names, test_timeout_secs())
}

/// Require every selected baseline test to pass under an explicit positive per-test timeout.
fn baseline_tests_with_timeout(
    binary: &Binary,
    names: &BTreeSet<TestName>,
    limit_secs: NonZeroU64,
) -> Result<(), ExecutionError> {
    if names.is_empty() {
        return Ok(());
    }
    let limit = Duration::from_secs(limit_secs.get());
    for name in names {
        let mut command = binary.command();
        command.args([
            "--exact",
            name.as_inner().as_str(),
            "--format",
            "pretty",
            "--test-threads",
            "1",
            "--show-output",
        ]);
        let Some(output) = run_with_timeout(&mut command, limit)? else {
            return Err(ExecutionError::BaselineTestsFailed {
                stdout: format!("[rti] baseline test {name} timed out after {limit_secs}s\n"),
                stderr: String::new(),
            });
        };
        let text = String::from_utf8_lossy(&output.stdout);
        if !(output.status.success()
            && result_body(&text, "test result: ok. 1 passed; 0 failed; 0 ignored;")
                .is_some_and(|body| has_result(body, name.as_inner(), LibtestStatus::Ok)))
        {
            return Err(ExecutionError::BaselineTestsFailed {
                stdout: text.into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
    }
    Ok(())
}

/// Resolve the positive per-test timeout (in seconds) for mutated test runs.
fn test_timeout_secs() -> NonZeroU64 {
    env::var("RTI_TEST_TIMEOUT_SECS")
        .ok()
        .and_then(|raw| raw.parse::<NonZeroU64>().ok())
        .unwrap_or(DEFAULT_TEST_TIMEOUT_SECS)
}

/// Return whether an I/O error is `ECHILD`, meaning this process no longer owns the child PID.
fn is_echild_io(err: &io::Error) -> bool {
    err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
}

/// Report whether `child` exited without reaping it so its process group can still be signaled.
fn child_exited_without_reaping(child: &Child) -> io::Result<bool> {
    let options = WaitIdOptions::EXITED
        .union(WaitIdOptions::NOHANG)
        .union(WaitIdOptions::NOWAIT);
    let info = retry_on_intr(|| waitid(WaitId::Pid(Pid::from_child(child)), options))
        .map_err(io::Error::from)?;
    Ok(info.is_some())
}

/// Terminate the child's process group (including grandchildren holding stdio pipes) and fallback-kill the leader.
fn kill_child_group(child: &mut Child) {
    let _ignored = retry_on_intr(|| kill_process_group(Pid::from_child(child), Signal::KILL));
    let _killed = child.kill();
}

/// Read an anonymous capture file from offset 0 into memory.
#[expect(
    clippy::verbose_file_reads,
    reason = "anonymous tempfile has no path for fs::read"
)]
fn read_capture(mut file: File) -> io::Result<Vec<u8>> {
    let _pos = file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    let _read = file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Outcome of polling a process-group-isolated subprocess.
///
/// Parameterized by timeout marker `T`: `()` for bounded test runs and `Infallible` for
/// unbounded commands so timeout arms are statically uninhabited on unbounded callers.
enum WaitOutcome<T> {
    /// The child exited before any timeout and without interruption.
    Exited,
    /// The optional wall-clock timeout elapsed while the child was still running.
    TimedOut(T),
    /// An outer termination signal (`SIGTERM`/`SIGINT`) arrived.
    Interrupted {
        /// Whether polling confirmed this process still owns the leader PID (false on `ECHILD`).
        owned: bool,
    },
    /// Polling the child failed with an OS error.
    PollError(io::Error),
}

/// Spawn `command` in its own process group with explicit `stdin` and anonymous temp-file stdout
/// and stderr capture.
fn spawn_isolated(command: &mut Command, stdin: Stdio) -> io::Result<(Child, File, File)> {
    let stdout_file = tempfile::tempfile()?;
    let stderr_file = tempfile::tempfile()?;
    let child = command
        .process_group(0)
        .stdin(stdin)
        .stdout(Stdio::from(stdout_file.try_clone()?))
        .stderr(Stdio::from(stderr_file.try_clone()?))
        .spawn()?;
    Ok((child, stdout_file, stderr_file))
}

/// Poll an isolated child until exit, optional timeout expiry, outer interruption, or poll error.
fn poll_isolated_child<T>(
    child: &Child,
    limit: Option<(Duration, T)>,
    interrupted: &AtomicBool,
    mut poll: impl FnMut(&Child) -> io::Result<bool>,
) -> WaitOutcome<T>
where
    T: Copy,
{
    let start = Instant::now();
    loop {
        if interrupted.load(Ordering::Acquire) {
            let owned = match poll(child) {
                Ok(_) => true,
                Err(err) => !is_echild_io(&err),
            };
            return WaitOutcome::Interrupted { owned };
        }
        match poll(child) {
            Ok(true) => {
                if interrupted.load(Ordering::Acquire) {
                    return WaitOutcome::Interrupted { owned: true };
                }
                return WaitOutcome::Exited;
            }
            Ok(false) => {}
            Err(err) => return WaitOutcome::PollError(err),
        }
        if let Some((budget, token)) = limit
            && start.elapsed() >= budget
        {
            if interrupted.load(Ordering::Acquire) {
                return WaitOutcome::Interrupted { owned: true };
            }
            return WaitOutcome::TimedOut(token);
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Terminate any remaining process-group members, reap an exited child, and read its capture files.
fn collect_exited_output(
    child: &mut Child,
    stdout_file: File,
    stderr_file: File,
) -> io::Result<Output> {
    kill_child_group(child);
    let exit_status = child.wait()?;
    let stdout = read_capture(stdout_file)?;
    let stderr = read_capture(stderr_file)?;
    Ok(Output {
        status: exit_status,
        stdout,
        stderr,
    })
}

/// Terminate and reap an isolated child process group when this process still owns its leader PID.
fn abort_isolated_child(child: &mut Child, owned: bool) {
    if owned {
        kill_child_group(child);
        let _reaped = child.wait();
    }
}

/// Run an unbounded subprocess in its own process group with explicit `stdin` and anonymous
/// temp-file capture using an injectable exit-poll predicate.
fn output_checked_with_stdin(
    command: &mut Command,
    stdin: Stdio,
    interrupted: &AtomicBool,
    poll: impl FnMut(&Child) -> io::Result<bool>,
) -> Result<Output, SubprocessError> {
    if interrupted.load(Ordering::Acquire) {
        return Err(SubprocessError::Interrupted);
    }
    let (mut child, stdout_file, stderr_file) =
        spawn_isolated(command, stdin).map_err(SubprocessError::Io)?;
    match poll_isolated_child::<Infallible>(&child, None, interrupted, poll) {
        WaitOutcome::Exited => {
            collect_exited_output(&mut child, stdout_file, stderr_file).map_err(SubprocessError::Io)
        }
        WaitOutcome::TimedOut(never) => match never {},
        WaitOutcome::Interrupted { owned } => {
            abort_isolated_child(&mut child, owned);
            Err(SubprocessError::Interrupted)
        }
        WaitOutcome::PollError(wait_err) => {
            abort_isolated_child(&mut child, !is_echild_io(&wait_err));
            Err(SubprocessError::Io(wait_err))
        }
    }
}

/// Run an unbounded subprocess in its own process group with `Stdio::null()` stdin and anonymous
/// temp-file capture using an injectable exit-poll predicate.
fn output_checked_with_poll(
    command: &mut Command,
    interrupted: &AtomicBool,
    poll: impl FnMut(&Child) -> io::Result<bool>,
) -> Result<Output, SubprocessError> {
    output_checked_with_stdin(command, Stdio::null(), interrupted, poll)
}

/// Run a subprocess to completion in an isolated process group with `Stdio::null()` stdin and
/// anonymous temp-file capture, killing its owned process group via `SIGKILL` on outer interrupt.
///
/// The 5ms poll loop forwards outer `SIGTERM`/`SIGINT` within `verus-mutants`'s 10s `SIGTERM`
/// grace window (matching `checkout::campaign`'s 10s runner grace). If the oracle process itself
/// is stalled past the runner's `SIGTERM` grace window, the runner's `SIGKILL` terminates the
/// oracle before it can kill its child group, leaving the isolated test or Cargo build running.
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the execution facade"
)]
pub(crate) fn output_checked(
    command: &mut Command,
    interrupted: &AtomicBool,
) -> Result<Output, SubprocessError> {
    output_checked_with_poll(command, interrupted, child_exited_without_reaping)
}

/// Run one test subprocess in its own process group with explicit `stdin`, an injectable
/// exit-poll predicate, and anonymous temp-file stdio capture.
fn run_with_timeout_with_stdin(
    command: &mut Command,
    stdin: Stdio,
    limit: Duration,
    interrupted: &AtomicBool,
    poll: impl FnMut(&Child) -> io::Result<bool>,
) -> Result<Option<Output>, ExecutionError> {
    if interrupted.load(Ordering::Acquire) {
        return Err(ExecutionError::Checkout(CheckoutError::Interrupted));
    }
    let (mut child, stdout_file, stderr_file) = spawn_isolated(command, stdin)?;
    match poll_isolated_child(&child, Some((limit, ())), interrupted, poll) {
        WaitOutcome::Exited => Ok(Some(collect_exited_output(
            &mut child,
            stdout_file,
            stderr_file,
        )?)),
        WaitOutcome::TimedOut(()) => {
            kill_child_group(&mut child);
            let _reaped = child.wait()?;
            Ok(None)
        }
        WaitOutcome::Interrupted { owned } => {
            abort_isolated_child(&mut child, owned);
            Err(ExecutionError::Checkout(CheckoutError::Interrupted))
        }
        WaitOutcome::PollError(wait_err) => {
            abort_isolated_child(&mut child, !is_echild_io(&wait_err));
            Err(ExecutionError::Io(wait_err))
        }
    }
}

/// Run one test subprocess in its own process group with `Stdio::null()` stdin, an injectable
/// exit-poll predicate, and anonymous temp-file stdio capture.
fn run_with_timeout_with_poll(
    command: &mut Command,
    limit: Duration,
    interrupted: &AtomicBool,
    poll: impl FnMut(&Child) -> io::Result<bool>,
) -> Result<Option<Output>, ExecutionError> {
    run_with_timeout_with_stdin(command, Stdio::null(), limit, interrupted, poll)
}

/// Run one test subprocess with a wall-clock timeout and outer-interrupt forwarding.
///
/// The 5ms poll loop sends `SIGKILL` to the owned test process group within `verus-mutants`'s
/// 10s `SIGTERM` grace window (matching `checkout::campaign`'s 10s runner grace). If the oracle
/// process itself is stalled past the runner's `SIGTERM` grace window, the runner's `SIGKILL`
/// terminates the oracle before it can kill its child group, leaving the isolated test or Cargo
/// build running.
fn run_with_timeout(
    command: &mut Command,
    limit: Duration,
) -> Result<Option<Output>, ExecutionError> {
    let interrupted = checkout::arm_interrupts()?;
    run_with_timeout_with_poll(command, limit, interrupted, child_exited_without_reaping)
}

/// Execute exact tests serially within one suite, recording the first failure.
fn suite(
    binary: &Binary,
    names: &BTreeSet<TestName>,
    path: &Path,
) -> Result<Suite, ExecutionError> {
    suite_with_timeout(binary, names, path, test_timeout_secs())
}

/// Execute exact tests serially within one suite under an explicit positive per-test timeout.
fn suite_with_timeout(
    binary: &Binary,
    names: &BTreeSet<TestName>,
    path: &Path,
    limit_secs: NonZeroU64,
) -> Result<Suite, ExecutionError> {
    use std::io::Write as _;
    let mut log = fs::File::create_new(path)?;
    let limit = Duration::from_secs(limit_secs.get());
    let mut suite = Suite {
        tests_run: Vec::new(),
        failure: None,
    };
    for name in names {
        let mut command = binary.command();
        command.args([
            "--exact",
            name.as_inner().as_str(),
            "--format",
            "pretty",
            "--test-threads",
            "1",
            "--show-output",
        ]);
        suite.tests_run.push(name.clone());
        let Some(output) = run_with_timeout(&mut command, limit)? else {
            writeln!(log, "[rti] test {name} timed out after {limit_secs}s")?;
            suite.failure = Some(SuiteFailure::TimedOut {
                limit_secs,
                test: name.clone(),
            });
            break;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        log.write_all(&output.stdout)?;
        log.write_all(&output.stderr)?;
        let exact = |status: LibtestStatus, summary: &str| {
            result_body(&text, summary)
                .is_some_and(|body| has_result(body, name.as_inner(), status))
        };
        if output.status.success()
            && exact(
                LibtestStatus::Ok,
                "test result: ok. 1 passed; 0 failed; 0 ignored;",
            )
        {
            continue;
        }
        if output.status.code() == Some(FAILED_TEST)
            && exact(
                LibtestStatus::Failed,
                "test result: FAILED. 0 passed; 1 failed; 0 ignored;",
            )
        {
            suite.failure = Some(SuiteFailure::AssertionFailed { test: name.clone() });
            break;
        }
        return Err(ExecutionError::UnattributableTestResult {
            name: name.as_inner().clone(),
            status: output.status.to_string(),
            log: path.to_path_buf(),
        });
    }
    Ok(suite)
}

/// Outcome of resolving one mutant suite against either the production or an external `[[test]]` binary.
enum SuiteBuild {
    /// Compiled optional external binary and matched exact test names.
    Ready(Option<Binary>, BTreeSet<TestName>),
    /// Located compiler type rejection introduced by this mutation.
    Rejected(Value),
}

/// Compile one optional external `[[test]]` binary for a mutant and match its suite names.
fn resolve_mutant_suite(
    cargo: &Path,
    campaign: &Campaign,
    item: &Challenge,
    prod_list: &BTreeSet<TestName>,
    suite_class: SuiteClass,
    external_target: Option<ExternalTestTarget>,
    journal: &Journal,
) -> Result<SuiteBuild, ExecutionError> {
    let (prefixes, expected_target, external_scope) = match suite_class {
        SuiteClass::Unit => (
            item.unit_prefixes.as_slice(),
            ExternalTestTarget::Unit,
            item.external_unit.as_ref(),
        ),
        SuiteClass::Property => (
            item.property_prefixes.as_slice(),
            ExternalTestTarget::Property,
            item.external_property.as_ref(),
        ),
    };
    let Some(ext_target) = external_target else {
        return Ok(SuiteBuild::Ready(None, matching_names(prod_list, prefixes)));
    };
    let Some(scope) = external_scope.filter(|_| ext_target == expected_target) else {
        return Err(ExecutionError::InvalidPersistedSuiteScope {
            id: item.candidate.id.clone(),
            suite: suite_class,
        });
    };
    let built = build_mutant(
        &campaign.root,
        cargo,
        item,
        BuildTarget::ExternalTest(ext_target),
        journal,
    )?;
    let ext_binary = match built {
        Build::Ready(binary) => binary,
        Build::Rejected(reason) => return Ok(SuiteBuild::Rejected(reason)),
    };
    let ext_list = listing(&ext_binary)?;
    let matched = if scope.prefixes().is_empty() {
        matching_names(&ext_list, prefixes)
    } else {
        matching_names(&ext_list, scope.prefixes())
    };
    Ok(SuiteBuild::Ready(Some(ext_binary), matched))
}

/// Run unit and property suites concurrently for one mutant and return both outcomes.
fn run_mutant_suites(
    campaign: &Campaign,
    id: &MutantId,
    unit_binary: &Binary,
    prop_binary: &Binary,
    scope: &Names,
    journal: &Journal,
) -> Result<(Suite, Suite), ExecutionError> {
    let observed_suite = |suite_class: SuiteClass, bin: &Binary, names: &BTreeSet<TestName>| {
        let label = suite_class.as_str();
        let log = campaign.output.join(format!("{id}.{label}.log"));
        journal.record(&JournalEvent::activity(
            "suite_started",
            Some(id),
            json!({"suite":label,"tests":names,"log":log}),
        )?)?;
        let suite_outcome = suite(bin, names, &log);
        let detail = match suite_outcome.as_ref() {
            Ok(completed) => json!({"suite":label,"result":completed}),
            Err(error) => json!({"suite":label,"error":error.to_string()}),
        };
        journal.record(&JournalEvent::activity("suite_finished", Some(id), detail)?)?;
        suite_outcome
    };
    let (unit_thread, property_thread) = thread::scope(|threads| {
        let unit = threads.spawn(|| observed_suite(SuiteClass::Unit, unit_binary, &scope.unit));
        let property =
            threads.spawn(|| observed_suite(SuiteClass::Property, prop_binary, &scope.property));
        (unit.join(), property.join())
    });
    let unit = unit_thread.map_err(|_panic| ExecutionError::SuiteWorkerPanicked {
        suite: SuiteClass::Unit,
    })??;
    let property = property_thread.map_err(|_panic| ExecutionError::SuiteWorkerPanicked {
        suite: SuiteClass::Property,
    })??;
    Ok((unit, property))
}

/// Establish equivalence baseline evidence using the execution boundary's interrupt latch.
fn baseline_equivalent(
    cargo: &Path,
    campaign: &Campaign,
    item: &Challenge,
) -> Result<(), ExecutionError> {
    let interrupted = checkout::arm_interrupts()?;
    equivalent::baseline_with_interrupt(
        &campaign.root,
        cargo,
        &campaign.output,
        item,
        interrupted,
    )?;
    Ok(())
}

/// Check equivalence policy for a surviving mutant using the execution boundary's interrupt latch.
fn check_equivalent(
    cargo: &Path,
    campaign: &Campaign,
    item: &Challenge,
) -> Result<Option<Value>, ExecutionError> {
    let interrupted = checkout::arm_interrupts()?;
    Ok(equivalent::check_with_interrupt(
        &campaign.root,
        cargo,
        &campaign.output,
        item,
        interrupted,
    )?)
}

/// Execute both independent suites for one applied mutant and publish its verdict receipt.
fn check_mutant(
    cargo: &Path,
    campaign: &Campaign,
    item: &Challenge,
    suites: SuiteExecution,
    journal: &Journal,
) -> Result<(), ExecutionError> {
    let id = &item.candidate.id;
    let prod_target = BuildTarget::Production(item.target_kind, &item.target_name);
    let result = build_mutant(&campaign.root, cargo, item, prod_target, journal)?;
    let binary = match result {
        Build::Ready(binary) => binary,
        Build::Rejected(reason) => {
            return receipt(campaign, item, CheckEvidence::Structure, reason);
        }
    };
    let prod_list = listing(&binary)?;
    let baseline: Names =
        serde_json::from_slice(&fs::read(campaign.output.join(format!("{id}.scope.json")))?)?;
    let (ext_unit_bin, unit_names) = match resolve_mutant_suite(
        cargo,
        campaign,
        item,
        &prod_list,
        SuiteClass::Unit,
        baseline.unit_target,
        journal,
    )? {
        SuiteBuild::Ready(bin, found) => (bin, found),
        SuiteBuild::Rejected(reason) => {
            return receipt(campaign, item, CheckEvidence::Structure, reason);
        }
    };
    let (ext_prop_bin, prop_names) = match resolve_mutant_suite(
        cargo,
        campaign,
        item,
        &prod_list,
        SuiteClass::Property,
        baseline.property_target,
        journal,
    )? {
        SuiteBuild::Ready(bin, found) => (bin, found),
        SuiteBuild::Rejected(reason) => {
            return receipt(campaign, item, CheckEvidence::Structure, reason);
        }
    };
    let scope = Names {
        unit: unit_names,
        property: prop_names,
        unit_target: baseline.unit_target,
        property_target: baseline.property_target,
    };
    if scope != baseline {
        return Err(ExecutionError::MutantChangedTestInventory {
            id: item.candidate.id.clone(),
        });
    }
    journal.record(&JournalEvent::activity(
        "mutant_tests_built",
        Some(id),
        json!({"artifact":binary.path,"scope":scope}),
    )?)?;
    let unit_binary = ext_unit_bin.as_ref().unwrap_or(&binary);
    let prop_binary = ext_prop_bin.as_ref().unwrap_or(&binary);
    let (unit, property) = {
        let _suite_lock = match suites {
            SuiteExecution::Direct => None,
            SuiteExecution::Serialized => Some(acquire_suite_lock(&campaign.output)?),
        };
        run_mutant_suites(campaign, id, unit_binary, prop_binary, &scope, journal)?
    };
    let equivalent_rule = if unit.failure.is_none() && property.failure.is_none() {
        check_equivalent(cargo, campaign, item)?
    } else {
        None
    };
    if let Some(policy) = equivalent_rule {
        return receipt(
            campaign,
            item,
            CheckEvidence::EquivalentByLint,
            json!({"unit":unit,"property":property,"policy":policy}),
        );
    }
    let evidence = if scope.unit.is_empty() || scope.property.is_empty() {
        CheckEvidence::Open
    } else {
        let unit_outcome = unit
            .failure
            .as_ref()
            .map_or(UnitOutcome::Survived, |_| UnitOutcome::Killed);
        let prop_outcome = property
            .failure
            .as_ref()
            .map_or(PropertyOutcome::Survived, |_| PropertyOutcome::Killed);
        CheckEvidence::Suites(unit_outcome, prop_outcome)
    };
    receipt(
        campaign,
        item,
        evidence,
        json!({"unit":unit,"property":property ,"artifact":binary.path}),
    )
}

/// Run original checks, worker-clone baseline verification, or both independent mutant suites.
pub(super) fn check(
    cargo: &Path,
    campaign: &Campaign,
    selected: &[&Challenge],
    mode: CheckMode<'_>,
    journal: &Journal,
) -> Result<(), ExecutionError> {
    match mode {
        CheckMode::FullBaseline => baseline(cargo, campaign, selected, journal),
        CheckMode::Mutant { item, suites } => check_mutant(cargo, campaign, item, suites, journal),
        CheckMode::WorkerBaseline => worker_baseline(cargo, campaign, selected, journal),
    }
}

/// Lazily build an external `[[test]]` binary inside a worker clone and record tests to verify.
struct WorkerExternalBaseline {
    /// Compiled unmutated external test binary inside the worker clone.
    binary: Binary,
    /// Complete listed test names in the worker's unmutated external binary.
    listed: BTreeSet<TestName>,
    /// Union of scoped tests to verify on this external binary.
    tests: BTreeSet<TestName>,
}

/// Resolve one suite's test names inside a worker clone against a persisted baseline target.
#[expect(
    clippy::too_many_arguments,
    reason = "worker suite verification binds Cargo, campaign, challenge, listings, external cache, and journal"
)]
fn resolve_worker_suite(
    cargo: &Path,
    campaign: &Campaign,
    item: &Challenge,
    prod_list: &BTreeSet<TestName>,
    suite_class: SuiteClass,
    persisted_target: Option<ExternalTestTarget>,
    externals: &mut BTreeMap<ExternalTestTarget, WorkerExternalBaseline>,
    prod_tests: &mut BTreeSet<TestName>,
    journal: &Journal,
) -> Result<BTreeSet<TestName>, ExecutionError> {
    use std::collections::btree_map::Entry;
    let (prefixes, expected_target, external_scope) = match suite_class {
        SuiteClass::Unit => (
            item.unit_prefixes.as_slice(),
            ExternalTestTarget::Unit,
            item.external_unit.as_ref(),
        ),
        SuiteClass::Property => (
            item.property_prefixes.as_slice(),
            ExternalTestTarget::Property,
            item.external_property.as_ref(),
        ),
    };
    let Some(ext_target) = persisted_target else {
        let matched = matching_names(prod_list, prefixes);
        prod_tests.extend(matched.iter().cloned());
        return Ok(matched);
    };
    let Some(scope) = external_scope.filter(|_| ext_target == expected_target) else {
        return Err(ExecutionError::InvalidPersistedSuiteScope {
            id: item.candidate.id.clone(),
            suite: suite_class,
        });
    };
    let entry = match externals.entry(ext_target) {
        Entry::Occupied(occupied) => occupied.into_mut(),
        Entry::Vacant(vacant) => {
            let binary = build_original(
                &campaign.root,
                cargo,
                item,
                BuildTarget::ExternalTest(ext_target),
                OriginalBuildMode::LintCapped,
                journal,
            )?;
            let listed = listing(&binary)?;
            vacant.insert(WorkerExternalBaseline {
                binary,
                listed,
                tests: BTreeSet::new(),
            })
        }
    };
    let matched = if scope.prefixes().is_empty() {
        matching_names(&entry.listed, prefixes)
    } else {
        matching_names(&entry.listed, scope.prefixes())
    };
    entry.tests.extend(matched.iter().cloned());
    Ok(matched)
}

/// Verify one Cargo target group's unmutated inventory and passing baseline tests inside a worker clone.
fn worker_baseline_target_group(
    cargo: &Path,
    campaign: &Campaign,
    items: &[&Challenge],
    journal: &Journal,
) -> Result<(), ExecutionError> {
    use core::iter;
    let first = items
        .first()
        .copied()
        .ok_or(ExecutionError::EmptySelectedTarget)?;
    let mut persisted = Vec::with_capacity(items.len());
    for item in items {
        let id = &item.candidate.id;
        let scope_path = campaign.output.join(format!("{id}.scope.json"));
        if !scope_path.try_exists()? {
            return Err(ExecutionError::MissingBaselineScope { id: id.clone() });
        }
        let expected: Names = serde_json::from_slice(&fs::read(scope_path)?)?;
        persisted.push((*item, expected));
    }
    let prod_target = BuildTarget::Production(first.target_kind, &first.target_name);
    let binary = build_original(
        &campaign.root,
        cargo,
        first,
        prod_target,
        OriginalBuildMode::LintCapped,
        journal,
    )?;
    let prod_list = listing(&binary)?;
    let mut prod_tests = BTreeSet::new();
    let mut externals: BTreeMap<ExternalTestTarget, WorkerExternalBaseline> = BTreeMap::new();
    for (item, expected) in persisted {
        let id = &item.candidate.id;
        if campaign
            .output
            .join(format!("{id}.policy-original.json"))
            .try_exists()?
        {
            baseline_equivalent(cargo, campaign, item)?;
        }
        let unit = resolve_worker_suite(
            cargo,
            campaign,
            item,
            &prod_list,
            SuiteClass::Unit,
            expected.unit_target,
            &mut externals,
            &mut prod_tests,
            journal,
        )?;
        let property = resolve_worker_suite(
            cargo,
            campaign,
            item,
            &prod_list,
            SuiteClass::Property,
            expected.property_target,
            &mut externals,
            &mut prod_tests,
            journal,
        )?;
        let observed = Names {
            unit,
            property,
            unit_target: expected.unit_target,
            property_target: expected.property_target,
        };
        if observed != expected {
            return Err(ExecutionError::WorkerBaselineInventoryMismatch { id: id.clone() });
        }
    }
    let _suite_lock = acquire_suite_lock(&campaign.output)?;
    for (bin, tests) in iter::once((&binary, &prod_tests)).chain(
        externals
            .values()
            .map(|entry| (&entry.binary, &entry.tests)),
    ) {
        baseline_tests(bin, tests)?;
        journal.record(&JournalEvent::activity(
            "worker_baseline_tests_passed",
            None,
            json!({"package": first.candidate.package, "artifact": bin.path, "tests": tests}),
        )?)?;
    }
    Ok(())
}

/// Verify unmutated baseline test inventory and passing execution across every target in a worker shard.
fn worker_baseline(
    cargo: &Path,
    campaign: &Campaign,
    selected: &[&Challenge],
    journal: &Journal,
) -> Result<(), ExecutionError> {
    let mut targets: BTreeMap<_, Vec<&Challenge>> = BTreeMap::new();
    for item in selected {
        targets
            .entry((&item.target_kind, &item.target_name))
            .or_default()
            .push(item);
    }
    for items in targets.into_values() {
        worker_baseline_target_group(cargo, campaign, &items, journal)?;
    }
    Ok(())
}

/// Cached strict and capped original build for one external `[[test]]` binary.
struct ExternalBaseline {
    /// Capped original test executable.
    binary: Binary,
    /// Test names listed from the capped original executable.
    capped_names: BTreeSet<TestName>,
    /// Test names listed from the strict original executable.
    strict_names: BTreeSet<TestName>,
    /// Union of baseline tests to execute against this binary.
    tests: BTreeSet<TestName>,
}

/// Lazily build and validate one external `[[test]]` binary for the original checkout.
fn ensure_external_baseline<'cache>(
    cache: &'cache mut BTreeMap<ExternalTestTarget, ExternalBaseline>,
    cargo: &Path,
    campaign: &Campaign,
    item: &Challenge,
    ext_target: ExternalTestTarget,
    journal: &Journal,
) -> Result<&'cache mut ExternalBaseline, ExecutionError> {
    use std::collections::btree_map::Entry;
    match cache.entry(ext_target) {
        Entry::Occupied(entry) => Ok(entry.into_mut()),
        Entry::Vacant(entry) => {
            let build_target = BuildTarget::ExternalTest(ext_target);
            let strict_binary = build_original(
                &campaign.root,
                cargo,
                item,
                build_target,
                OriginalBuildMode::Strict,
                journal,
            )?;
            let binary = build_original(
                &campaign.root,
                cargo,
                item,
                build_target,
                OriginalBuildMode::LintCapped,
                journal,
            )?;
            for original in [&strict_binary, &binary] {
                checkout::validate_test_inputs(&campaign.root, &campaign.tree, &original.path)?;
            }
            let strict_names = listing(&strict_binary)?;
            let capped_names = listing(&binary)?;
            Ok(entry.insert(ExternalBaseline {
                binary,
                capped_names,
                strict_names,
                tests: BTreeSet::new(),
            }))
        }
    }
}

/// Resolve one suite's baseline names, falling back to an external `[[test]]` target when empty.
#[expect(
    clippy::too_many_arguments,
    reason = "suite baseline resolution binds Cargo, campaign, challenge, inventories, and external cache"
)]
fn resolve_baseline_suite(
    cargo: &Path,
    campaign: &Campaign,
    item: &Challenge,
    prod_strict: &BTreeSet<TestName>,
    prod_capped: &BTreeSet<TestName>,
    suite_class: SuiteClass,
    prefixes: &[TestPrefix],
    external: Option<&ExternalSuiteScope>,
    externals: &mut BTreeMap<ExternalTestTarget, ExternalBaseline>,
    prod_all: &mut BTreeSet<TestName>,
    journal: &Journal,
) -> Result<(BTreeSet<TestName>, Option<ExternalTestTarget>), ExecutionError> {
    let capped = matching_names(prod_capped, prefixes);
    let strict = matching_names(prod_strict, prefixes);
    if capped != strict {
        return Err(ExecutionError::LintCapChangedInventory { external: false });
    }
    if !capped.is_empty() {
        prod_all.extend(capped.iter().cloned());
        return Ok((capped, None));
    }
    if let Some(ext_scope) = external {
        let ext_target = match suite_class {
            SuiteClass::Unit => ExternalTestTarget::Unit,
            SuiteClass::Property => ExternalTestTarget::Property,
        };
        let entry =
            ensure_external_baseline(externals, cargo, campaign, item, ext_target, journal)?;
        let (ext_capped, ext_strict) = if ext_scope.prefixes().is_empty() {
            (
                matching_names(&entry.capped_names, prefixes),
                matching_names(&entry.strict_names, prefixes),
            )
        } else {
            (
                matching_names(&entry.capped_names, ext_scope.prefixes()),
                matching_names(&entry.strict_names, ext_scope.prefixes()),
            )
        };
        if ext_capped != ext_strict {
            return Err(ExecutionError::LintCapChangedInventory { external: true });
        }
        if !ext_capped.is_empty() {
            entry.tests.extend(ext_capped.iter().cloned());
            return Ok((ext_capped, Some(ext_target)));
        }
    }
    Ok((capped, None))
}

/// Run baseline checks for one Cargo target group and persist each candidate's scope.
fn baseline_target_group(
    cargo: &Path,
    campaign: &Campaign,
    items: &[&Challenge],
    journal: &Journal,
) -> Result<(), ExecutionError> {
    use core::iter;
    let first = items
        .first()
        .copied()
        .ok_or(ExecutionError::EmptySelectedTarget)?;
    let prod_target = BuildTarget::Production(first.target_kind, &first.target_name);
    let strict_binary = build_original(
        &campaign.root,
        cargo,
        first,
        prod_target,
        OriginalBuildMode::Strict,
        journal,
    )?;
    let binary = build_original(
        &campaign.root,
        cargo,
        first,
        prod_target,
        OriginalBuildMode::LintCapped,
        journal,
    )?;
    for original in [&strict_binary, &binary] {
        checkout::validate_test_inputs(&campaign.root, &campaign.tree, &original.path)?;
    }
    let strict_names = listing(&strict_binary)?;
    let capped_names = listing(&binary)?;
    let mut all = BTreeSet::new();
    let mut externals: BTreeMap<ExternalTestTarget, ExternalBaseline> = BTreeMap::new();
    let mut scopes = Vec::new();
    for item in items {
        baseline_equivalent(cargo, campaign, item)?;
        let (unit, unit_target) = resolve_baseline_suite(
            cargo,
            campaign,
            item,
            &strict_names,
            &capped_names,
            SuiteClass::Unit,
            &item.unit_prefixes,
            item.external_unit.as_ref(),
            &mut externals,
            &mut all,
            journal,
        )?;
        let (property, property_target) = resolve_baseline_suite(
            cargo,
            campaign,
            item,
            &strict_names,
            &capped_names,
            SuiteClass::Property,
            &item.property_prefixes,
            item.external_property.as_ref(),
            &mut externals,
            &mut all,
            journal,
        )?;
        if unit_target == property_target && !unit.is_disjoint(&property) {
            return Err(ExecutionError::OverlappingSuiteScopes);
        }
        scopes.push((
            &item.candidate.id,
            Names {
                unit,
                property,
                unit_target,
                property_target,
            },
        ));
    }
    for (bin, tests) in iter::once((&binary, &all)).chain(
        externals
            .values()
            .map(|entry| (&entry.binary, &entry.tests)),
    ) {
        baseline_tests(bin, tests)?;
        journal.record(&JournalEvent::activity(
            "baseline_tests_passed",
            None,
            json!({"package":first.candidate.package ,"artifact":bin.path,"tests":tests}),
        )?)?;
    }
    for (id, scope) in scopes {
        fs::write(
            campaign.output.join(format!("{id}.scope.json")),
            serde_json::to_vec(&scope)?,
        )?;
    }
    Ok(())
}

/// Run the union of selected original tests per Cargo target and persist each scope.
fn baseline(
    cargo: &Path,
    campaign: &Campaign,
    selected: &[&Challenge],
    journal: &Journal,
) -> Result<(), ExecutionError> {
    let mut targets: BTreeMap<_, Vec<&Challenge>> = BTreeMap::new();
    for item in selected {
        targets
            .entry((&item.target_kind, &item.target_name))
            .or_default()
            .push(item);
    }
    for items in targets.into_values() {
        baseline_target_group(cargo, campaign, &items, journal)?;
    }
    Ok(())
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "failed fixture setup or execution must fail this test"
    )]
    //! Isolate Cargo and libtest with executable adapters; keep the real journal and Git input tree.
    use super::{
        Campaign, Challenge, CheckEvidence, CheckMode, Journal, Path, SuiteExecution, check, fs,
        json,
    };
    use crate::execution::{Candidate, Observation};
    use crate::mutation::{ExternalSuiteScope, MutantId, MutationCampaign};
    use crate::selection::TestPrefix;
    use crate::test_support::write_test_executable;
    use crate::workspace::{PackageName, TargetName};
    use crate::{EditSpan, SourceSubstitution};
    use rustix::process::Pid;
    use serde_json::Value;
    use std::collections::BTreeSet;
    use std::process::Command;
    use std::sync::Arc;

    /// Build a validated fixture substitution wrapped in `Arc` for test challenges.
    fn fixture_substitution(
        start: usize,
        end: usize,
        original: &str,
        replacement: &str,
    ) -> Arc<SourceSubstitution> {
        Arc::new(
            SourceSubstitution::try_new(
                EditSpan::try_new(start, end).expect("fixture span"),
                original.to_owned(),
                replacement.to_owned(),
            )
            .expect("fixture substitution"),
        )
    }

    /// The fixture libtest follows Cargo's arguments and emits rows typical of libtest.
    const LIBTEST: &str = r#"#!/bin/sh
set -eu
test "${PROPTEST_DISABLE_FAILURE_PERSISTENCE:-}" = 1 || exit 85
if test "$1" = --list; then cat names; exit; fi
mode=$(cat mode)
case "$mode:$*" in noisy*:*--show-output*) ;; noisy*) exit 83 ;; esac
count=0
for arg in "$@"; do
  case "$arg" in
    tests::*|proptests::*)
      count=$((count+1))
      case "$arg-$mode" in
        *-noisy-pass) echo "test $arg ... tool outputok"; continue ;;
        *-noisy-fail|*-noisy-other|*-noisy-heading|*-noisy-count)
          echo "test $arg ... tool outputFAILED"
          if [ "$mode" != noisy-fail ]; then echo "test $arg ... FAILED"; fi
          if [ "$mode" = noisy-count ]; then
            echo "test result: FAILED. 0 passed; 1 failed; 0 ignored;"
            echo; echo "failures:"; echo "    $arg"; echo
            echo "test result: FAILED. 0 passed; 0 failed; 1 ignored;"; exit 101
          fi
          case "$mode" in
            noisy-other) echo; echo "failures:"; echo "    another::test" ;;
            noisy-heading) echo; echo "successes:"; echo "    $arg" ;;
            *) echo; echo "failures:"; echo "    $arg" ;;
          esac
          echo; echo "test result: FAILED. 0 passed; 1 failed; 0 ignored;"; exit 101 ;;
        *-should-panic-pass) echo "test $arg - should panic ... ok"; continue ;;
        *-should-panic-fail) echo "test $arg - should panic ... FAILED"; echo "test result: FAILED. 0 passed; 1 failed; 0 ignored;"; exit 101 ;;
        tests::*-unit|tests::*-both|proptests::*-property|proptests::*-both)
          echo "test $arg ... FAILED"; echo "test result: FAILED. 0 passed; 1 failed; 0 ignored;"; exit 101 ;;
        *-row) echo "test $arg ... FAILED"; exit 101 ;;
        *-wrong) echo "test a_different_test ... FAILED"; echo "test result: FAILED. 0 passed; 1 failed; 0 ignored;"; exit 101 ;;
        *-exit) echo "test $arg ... ok"; echo "test result: ok. 1 passed; 0 failed; 0 ignored;"; exit 101 ;;
        *-fake) echo "test $arg ... FAILED"; echo "test result: FAILED. 0 passed; 1 failed; 0 ignored;"; exit 0 ;;
      esac
      echo "test $arg ... ok";;
  esac
done
if [ "$mode" = noisy-ignored ]; then
  echo "test result: ok. $count passed; 0 failed; 0 ignored;"
  echo; echo "successes:"
  for arg in "$@"; do case "$arg" in tests::*|proptests::*) echo "    $arg";; esac; done
  echo; echo "test result: ok. 1 passed; 0 failed; 1 ignored;"; exit 0
fi
if [ "$mode" = noisy-pass ]; then
  echo; echo "successes:"
  for arg in "$@"; do case "$arg" in tests::*|proptests::*) echo "    $arg";; esac; done
  echo
fi
echo "test result: ok. $count passed; 0 failed; 0 ignored;"
"#;

    /// Run a helper command in the fixture and return its actual response.
    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .expect("run git");
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .expect("UTF-8 output")
            .trim_end()
            .into()
    }

    /// Make a disposable executable used by the subprocess adapters.
    pub(super) fn executable(path: &Path, body: &str) {
        write_test_executable(path, body).expect("write fixture executable");
    }

    /// Exercise independent kills and failure attribution across a generated test-module name.
    #[expect(
        clippy::too_many_lines,
        reason = "keep the target, subprocesses and baseline/mutant expectations together"
    )]
    #[expect(
        clippy::indexing_slicing,
        reason = "the fixture creates each object and its primary diagnostic span before editing"
    )]
    pub(super) fn scenario(owner: &str) {
        use crate::checkout::GitTreeId;
        use crate::workspace::SourcePath;
        dynamic_library_path_contract(owner);
        let dir = tempfile::tempdir().expect("fixture");
        let root = dir.path().canonicalize().expect("absolute fixture");
        let package = root.join("pkg");
        fs::create_dir_all(&package).expect("member directory");
        fs::write(package.join("Cargo.toml"), "[workspace]\n").expect("member manifest");
        fs::write(package.join("lib.rs"), "pub fn check(){}").expect("fixture input");
        git(&root, &["init", "-q"]);
        git(&root, &["add", "pkg/lib.rs"]);
        let tree =
            GitTreeId::try_new(git(&root, &["write-tree"])).expect("canonical fixture tree ID");
        let item = Challenge {
            candidate: Candidate {
                id: MutantId::try_new("one".to_owned()).expect("valid fixture mutant ID"),
                campaign: MutationCampaign::Rust,
                package: PackageName::try_new("member".to_owned()).expect("valid fixture package"),
                file: SourcePath::try_new("pkg/lib.rs".to_owned()).expect("fixture path"),
                function: Some(owner.into()),
                substitution: fixture_substitution(0, 1, "a", "b"),
            },
            external_property: None,
            external_unit: None,
            target_name: TargetName::try_new("chosen".to_owned()).expect("valid fixture target"),
            target_kind: super::TargetKind::Cdylib,
            unit_prefixes: vec![
                TestPrefix::try_new(format!("tests::{owner}::")).expect("unit prefix"),
            ],
            property_prefixes: vec![
                TestPrefix::try_new(format!("proptests::{owner}::")).expect("property prefix"),
            ],
            verus_verified: false,
        };
        let program = root.join("cargo");
        let binary = package.join("libtest");
        let artifact = json!({"reason":"compiler-artifact","fresh":false,"target":{"name":"chosen","kind":["cdylib"]},"profile":{"test":true},
            "manifest_path":package.join("Cargo.toml"),"executable":binary});
        let other_binary = package.join("other-target");
        executable(&other_binary, "#!/bin/sh\nexit 84\n");
        let mut other_kind = artifact.clone();
        other_kind["executable"] = json!(other_binary);
        let mut other_name = other_kind.clone();
        other_name["target"]["name"] = json!("another");
        other_kind["target"]["kind"] = json!(["bin"]);
        let compiler_error = json!({"reason":"compiler-message", "package_id":"member-id", "manifest_path":package.join("Cargo.toml"),
            "target":artifact["target"], "message":{"level":"error","message":"type mismatch","code":{"code":"E0308"},
            "spans":[{"expansion":null,"is_primary":true,"file_name":"lib.rs","byte_start":*item.candidate.substitution.span().start(),"byte_end":*item.candidate.substitution.span().end()}]}});
        fs::write(root.join("compiler-error"), compiler_error.to_string())
            .expect("compiler message");
        let mut elsewhere = compiler_error.clone();
        elsewhere["message"]["spans"][0]["file_name"] = json!("src/other.rs");
        fs::write(root.join("other-error"), elsewhere.to_string()).expect("another source path");
        let mut foreign_error = compiler_error;
        foreign_error["package_id"] = json!("outer-id");
        fs::write(root.join("foreign-error"), foreign_error.to_string())
            .expect("foreign package diagnostic");
        let dependencies = root.join("target/debug/deps");
        fs::create_dir_all(&dependencies).expect("Cargo dependency directory");
        let library = dependencies.join("libdep123-abc.rlib");
        let depinfo = dependencies.join("dep123-abc.d");
        let dependency = json!({"reason":"compiler-artifact", "fresh":true, "target":{"name":"dep123","kind":["lib"]}, "profile":{"test":false}, "manifest_path":package.join("Cargo.toml"), "filenames":[library]});
        let script_dir = root.join("build-script");
        fs::create_dir_all(&script_dir).expect("build script directory");
        let script_depinfo = script_dir.join("build_script_build-123.d");
        fs::write(
            &script_depinfo,
            format!("{}: build.rs\n", script_depinfo.display()),
        )
        .expect("write script dep-info");
        let script = script_dir.join("build-script-build");
        fs::write(&script, "").expect("build script executable");
        let build_script = json!({"reason":"compiler-artifact","fresh":true,"profile":{"test":false},
            "manifest_path":package.join("Cargo.toml"),"filenames":[script]});
        let external_package = tempfile::tempdir().expect("external package");
        let external_manifest = external_package.path().join("Cargo.toml");
        fs::write(&external_manifest, "[workspace]\n").expect("external manifest");
        let external = json!({"reason":"compiler-artifact","fresh":true,"profile":{"test":false},
            "manifest_path":external_manifest});
        let rebuilt = json!({"reason":"compiler-artifact","manifest_path":package.join("Cargo.toml"),"fresh":false,"profile":{"test":false}});
        let message = json!({"reason":"compiler-message","fresh":true,"profile":{"test":false}});
        fs::write(
            root.join("artifacts"),
            format!("{dependency}\n{build_script}\n{external}\n{rebuilt}\n{message}\n{other_name}\n{other_kind}\n{artifact}\n"),
        )
        .expect("write Cargo inventory");
        executable(
            &program,
            r#"#!/bin/sh
set -eu
if [ "$1" = pkgid ]; then
  [ "$*" = "pkgid --locked -p member" ] || exit 18
  case "$(cat pkg/mode)" in
    missing-id) exit 42 ;;
    blank-id) echo ;;
    *) echo member-id ;;
  esac
  exit 0
fi
case "$*" in *--all-features*) ;; *) exit 18 ;; esac
case "$*" in *--lib*) ;; *) exit 18 ;; esac
case "$1:$*" in
  test:*--cap-lints*) exit 19 ;;
  test:*) ;;
  rustc:*"--cap-lints allow"*) ;;
  *) exit 19 ;;
esac
case "$*" in
  *--remap-path-scope=macro,coverage,debuginfo,object)
    case "$(cat pkg/mode)" in
      remapped) cat other-error; exit 101 ;;
      retry-succeeded) cat compiler-error; exit 0 ;;
      scope-conflict) echo "Option 'remap-path-scope' given more than once" >&2; exit 101 ;;
    esac ;;
esac
case "$(cat pkg/mode)" in
  type-mismatch|remapped|retry-succeeded|scope-conflict|missing-id|blank-id) cat compiler-error; exit 101 ;;
  foreign-package) cat foreign-error; exit 101 ;;
esac
cat artifacts
"#,
        );
        executable(&binary, LIBTEST);
        fs::write(
            binary.with_added_extension("d"),
            format!("{}: pkg/lib.rs\n\npkg/lib.rs:\n", binary.display()),
        )
        .expect("write dep-info");
        let unit = format!("tests::{owner}::boundary");
        let property = format!("proptests::{owner}::model");
        let inventory = format!(
            "{unit}: test\n{property}: test\ntests::{owner}::nested::unrelated: test\ntests::{owner}::only_bench: benchmark\nunrelated: test\n"
        );
        for mode in [
            "both",
            "unit",
            "property",
            "miss",
            "row",
            "wrong",
            "exit",
            "fake",
            "bad-base",
            "foreign-dependency",
            "should-panic-pass",
            "should-panic-fail",
            "noisy-pass",
            "noisy-fail",
            "noisy-other",
            "noisy-heading",
            "noisy-count",
            "noisy-ignored",
            "type-mismatch",
            "remapped",
            "retry-succeeded",
            "scope-conflict",
            "foreign-package",
            "missing-id",
            "blank-id",
            "malformed-list",
            "duplicate-list",
            "unknown-kind",
            "empty-name",
            "bad-name",
            "unit-only",
            "property-only",
        ] {
            let origin = if mode == "foreign-dependency" {
                package.join("wrong.d")
            } else {
                depinfo.clone()
            };
            fs::write(&depinfo, format!("{}: pkg/lib.rs\n", origin.display()))
                .expect("local library dep-info");
            let list = match mode {
                "unit-only" => format!("{unit}: test"),
                "property-only" => format!("{property}: test"),
                "malformed-list" => "custom test output".into(),
                "duplicate-list" => format!("{unit}: test\n{unit}: test"),
                "unknown-kind" => format!("{unit}: case"),
                "empty-name" => ": test".into(),
                "bad-name" => "bad name: test".into(),
                _ => inventory.clone(),
            };
            fs::write(package.join("names"), list).expect("list exact names");
            let output = root.join(mode);
            fs::create_dir_all(&output).expect("create evidence");
            let journal = Journal::create(&output, &tree).expect("create journal");
            let campaign = Campaign {
                tree: tree.clone(),
                root: root.clone(),
                output: output.clone(),
                selected: vec![item.clone()],
            };
            if matches!(
                mode,
                "bad-base"
                    | "noisy-ignored"
                    | "foreign-dependency"
                    | "malformed-list"
                    | "duplicate-list"
                    | "unknown-kind"
                    | "empty-name"
                    | "bad-name"
            ) {
                let outcome = match mode {
                    "bad-base" => "both",
                    "noisy-ignored" => mode,
                    _ => "miss",
                };
                fs::write(package.join("mode"), outcome).expect("configure original test outcome");
                let err = check(
                    &program,
                    &campaign,
                    &[&item],
                    CheckMode::FullBaseline,
                    &journal,
                )
                .expect_err("failing original stops the run");
                assert_baseline_rejection(mode, &err);
                continue;
            }
            let original = if mode.starts_with("should-panic") {
                "should-panic-pass"
            } else if mode.starts_with("noisy") {
                "noisy-pass"
            } else {
                "miss"
            };
            fs::write(package.join("mode"), original).expect("healthy original");
            check(
                &program,
                &campaign,
                &[&item],
                CheckMode::FullBaseline,
                &journal,
            )
            .expect("original accepted");
            fs::write(package.join("mode"), mode).expect("set mutant behavior");
            let outcome = check(
                &program,
                &campaign,
                &[&item],
                CheckMode::Mutant {
                    item: &item,
                    suites: SuiteExecution::Direct,
                },
                &journal,
            );
            if matches!(
                mode,
                "row"
                    | "wrong"
                    | "exit"
                    | "fake"
                    | "foreign-package"
                    | "blank-id"
                    | "missing-id"
                    | "remapped"
                    | "retry-succeeded"
                    | "scope-conflict"
                    | "noisy-other"
                    | "noisy-heading"
                    | "noisy-count"
            ) {
                let err = outcome.expect_err("invalid mutant mode must fail");
                assert_mutant_rejection(mode, &err);
                assert!(!output.join("one.json").exists());
                continue;
            }
            outcome.expect("completed both suites");
            let observation: Observation =
                serde_json::from_slice(&fs::read(output.join("one.json")).expect("read receipt"))
                    .expect("valid receipt");
            if mode == "type-mismatch" {
                assert_eq!(observation.evidence, CheckEvidence::Structure);
                continue;
            }
            if matches!(mode, "unit-only" | "property-only") {
                assert_eq!(observation.evidence, CheckEvidence::Open);
                continue;
            }
            assert_eq!(
                observation.evidence,
                CheckEvidence::Suites(
                    if matches!(mode, "unit" | "both" | "noisy-fail" | "should-panic-fail") {
                        crate::UnitOutcome::Killed
                    } else {
                        crate::UnitOutcome::Survived
                    },
                    if matches!(
                        mode,
                        "property" | "both" | "noisy-fail" | "should-panic-fail"
                    ) {
                        crate::PropertyOutcome::Killed
                    } else {
                        crate::PropertyOutcome::Survived
                    }
                )
            );
            assert_eq!(observation.detail["unit"]["tests_run"], json!([unit]));
            assert_eq!(
                observation.detail["property"]["tests_run"],
                json!([property])
            );
        }
    }

    /// Assert the exact typed error returned by each failing baseline fixture mode.
    #[expect(
        clippy::rest_pattern_accessible_field,
        reason = "test asserts variant identity without destructuring every payload field"
    )]
    fn assert_baseline_rejection(mode: &str, err: &super::ExecutionError) {
        use crate::artifacts::ArtifactsError;

        let matched = match mode {
            "bad-base" | "noisy-ignored" => {
                matches!(err, super::ExecutionError::BaselineTestsFailed { .. })
            }
            "foreign-dependency" => matches!(
                err,
                super::ExecutionError::Artifacts(ArtifactsError::CachedOutputForeignOrigin { .. })
            ),
            "malformed-list" => matches!(err, super::ExecutionError::UnrecognizedLibtestListing),
            "duplicate-list" => matches!(err, super::ExecutionError::DuplicateLibtestName { .. }),
            "unknown-kind" => matches!(err, super::ExecutionError::UnexpectedLibtestKind { .. }),
            "empty-name" => matches!(err, super::ExecutionError::EmptyLibtestName),
            "bad-name" => matches!(
                err,
                super::ExecutionError::MalformedLibtestName { name } if name == "bad name"
            ),
            _ => false,
        };
        assert!(
            matched,
            "unexpected baseline error for mode {mode}: {err:?}"
        );
    }

    /// Assert the exact typed error returned by each failing mutant fixture mode.
    #[expect(
        clippy::rest_pattern_accessible_field,
        reason = "test asserts variant identity without destructuring every payload field"
    )]
    fn assert_mutant_rejection(mode: &str, err: &super::ExecutionError) {
        let matched = match mode {
            "row" | "wrong" | "exit" | "fake" | "noisy-other" | "noisy-heading" | "noisy-count" => {
                matches!(err, super::ExecutionError::UnattributableTestResult { .. })
            }
            "foreign-package" => matches!(err, super::ExecutionError::TestBuildFailed { .. }),
            "blank-id" => matches!(err, super::ExecutionError::EmptyPackageId { .. }),
            "missing-id" => matches!(err, super::ExecutionError::PackageResolveFailed { .. }),
            "remapped" | "retry-succeeded" | "scope-conflict" => {
                matches!(err, super::ExecutionError::UnconfirmedPhysicalTypeError)
            }
            _ => false,
        };
        assert!(matched, "unexpected mutant error for mode {mode}: {err:?}");
    }

    /// Exercise `package_id` success, argument forwarding, empty output, and nonzero exit.
    pub(super) fn package_id_contract(package: &str) {
        let dir = tempfile::tempdir().expect("pkgid fixture");
        let cargo = dir.path().join("fake-cargo");
        let expected = format!("path+file:///workspace/{package}#{package}@0.1.0");
        executable(
            &cargo,
            &format!(
                "#!/bin/sh\nset -eu\ntest \"$1\" = pkgid\ntest \"$2\" = --locked\ntest \"$3\" = -p\ntest \"$4\" = '{package}'\nprintf '%s\\n' '{expected}'\n"
            ),
        );
        assert_eq!(
            super::package_id(dir.path(), &cargo, package)
                .expect("resolved package id")
                .as_inner(),
            &expected
        );
        executable(&cargo, "#!/bin/sh\nset -eu\nprintf '\\n'\n");
        let empty =
            super::package_id(dir.path(), &cargo, package).expect_err("empty package id must fail");
        assert!(matches!(
            empty,
            super::ExecutionError::EmptyPackageId {
                source: super::PackageIdError::Empty
            }
        ));
        let empty_chain = crate::format_error_chain(&empty);
        assert_eq!(
            empty_chain,
            "Cargo returned an empty package ID: string must not be empty"
        );
        assert_eq!(empty_chain.matches("string must not be empty").count(), 1);
        executable(&cargo, "#!/bin/sh\necho bad >&2\nexit 1\n");
        let failed = super::package_id(dir.path(), &cargo, package)
            .expect_err("nonzero pkgid exit must fail");
        assert!(matches!(
            failed,
            super::ExecutionError::PackageResolveFailed {
                package: failed_pkg,
                diagnostic,
            } if failed_pkg == package && diagnostic.contains("bad")
        ));
    }

    /// Exercise `dynamic_library_path` ordering, parent filtering, inherited paths, and rustc failures.
    fn dynamic_library_path_contract(stem: &str) {
        use std::env::split_paths;
        use std::ffi::OsStr;

        let dir = tempfile::tempdir().expect("libdir fixture");
        let rustc = dir.path().join("fake-rustc");
        let target_libdir = dir.path().join(format!("{stem}-target-lib"));
        let sysroot = dir.path().join(format!("{stem}-sysroot"));
        let inherited = dir.path().join(format!("{stem}-existing"));
        executable(
            &rustc,
            &format!(
                "#!/bin/sh\nset -eu\ntest \"$*\" = \"--print target-libdir --print sysroot\"\nprintf '%s\\n%s\\n' '{}' '{}'\n",
                target_libdir.display(),
                sysroot.display()
            ),
        );
        let binary = dir.path().join("deps").join(stem);
        let joined = super::dynamic_library_path(
            dir.path(),
            &binary,
            rustc.as_os_str(),
            &[],
            Some(inherited.as_os_str()),
        )
        .expect("dynamic library path");
        assert_eq!(
            split_paths(&joined).collect::<Vec<_>>(),
            vec![
                dir.path().join("deps"),
                dir.path().to_path_buf(),
                target_libdir.clone(),
                sysroot.join("lib"),
                inherited
            ]
        );
        let configured = super::Binary {
            path: binary.clone(),
            package: dir.path().to_path_buf(),
            library_path: joined.clone(),
            cargo_env: Vec::new(),
        };
        let command = configured.command();
        assert_eq!(command.get_current_dir(), Some(dir.path()));
        assert!(command.get_envs().any(|(key, value)| {
            key == OsStr::new(super::DYNAMIC_LIBRARY_PATH) && value == Some(joined.as_os_str())
        }));
        let manifest_path = dir.path().join("Cargo.toml");
        let resolved = super::Binary::new(
            dir.path(),
            binary.clone(),
            &manifest_path,
            "demo",
            None,
            &[],
        )
        .expect("binary with host rustc library paths");
        assert!(split_paths(&resolved.library_path).any(|entry| entry == dir.path().join("deps")));
        let bare =
            super::dynamic_library_path(dir.path(), Path::new(stem), rustc.as_os_str(), &[], None)
                .expect("bare binary path");
        assert_eq!(
            split_paths(&bare).collect::<Vec<_>>(),
            vec![target_libdir, sysroot.join("lib")]
        );
        executable(&rustc, "#!/bin/sh\nset -eu\nprintf '\\n/sysroot\\n'\n");
        let empty_libdir =
            super::dynamic_library_path(dir.path(), &binary, rustc.as_os_str(), &[], None)
                .expect_err("empty target-libdir must fail");
        assert!(matches!(
            empty_libdir,
            super::ExecutionError::EmptyTargetLibdir
        ));
        executable(&rustc, "#!/bin/sh\nset -eu\nprintf '/target-lib\\n\\n'\n");
        let empty_sysroot =
            super::dynamic_library_path(dir.path(), &binary, rustc.as_os_str(), &[], None)
                .expect_err("empty sysroot must fail");
        assert!(matches!(empty_sysroot, super::ExecutionError::EmptySysroot));
        executable(&rustc, "#!/bin/sh\necho bad >&2\nexit 1\n");
        let failed =
            super::dynamic_library_path(dir.path(), &binary, OsStr::new(&rustc), &[], None)
                .expect_err("nonzero rustc exit must fail");
        assert!(matches!(
            failed,
            super::ExecutionError::RustcLibraryDirsFailed { diagnostic }
                if diagnostic.contains("bad")
        ));
    }

    /// Serialize a campaign to `campaign.json`, verify flat external wire fields, and decode it back.
    fn round_trip_external_campaign(out: &Path, campaign: &Campaign) -> Campaign {
        let path = out.join("campaign.json");
        let bytes = serde_json::to_vec(campaign).expect("serialize campaign");
        fs::write(&path, &bytes).expect("write campaign.json");
        let wire: Value = serde_json::from_slice(&bytes).expect("parse campaign wire json");
        let first = wire
            .get("selected")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .expect("first wire challenge");
        assert_eq!(first.get("external_unit_target"), Some(&json!("unit")));
        assert_eq!(
            first.get("external_property_target"),
            Some(&json!("property"))
        );
        assert!(first.get("external_unit_prefixes").is_some());
        assert!(first.get("external_property_prefixes").is_some());
        assert!(first.get("external_unit").is_none());
        assert!(first.get("external_property").is_none());
        serde_json::from_slice(&fs::read(&path).expect("read campaign.json"))
            .expect("deserialize campaign.json")
    }

    /// Confirm tampered persisted scope targets are rejected before compiling any external binary.
    fn assert_corrupted_scope_rejected(
        cargo: &Path,
        campaign: &Campaign,
        loaded: &Challenge,
        journal: &Journal,
    ) {
        let scope_path = campaign.output.join("ext-1.scope.json");
        let original_scope = fs::read(&scope_path).expect("read persisted scope");
        let mut swapped: Value = serde_json::from_slice(&original_scope).expect("parse scope");
        if let Some(obj) = swapped.as_object_mut() {
            let _prev = obj.insert(String::from("unit_target"), json!("property"));
        }
        fs::write(
            &scope_path,
            serde_json::to_vec(&swapped).expect("encode swapped scope"),
        )
        .expect("write swapped scope");
        let swapped_err = check(
            cargo,
            campaign,
            &[loaded],
            CheckMode::Mutant {
                item: loaded,
                suites: SuiteExecution::Direct,
            },
            journal,
        )
        .expect_err("swapped persisted unit_target must be rejected");
        assert!(matches!(
            swapped_err,
            super::ExecutionError::InvalidPersistedSuiteScope {
                id,
                suite: super::SuiteClass::Unit,
            } if id.as_inner() == "ext-1"
        ));
        fs::write(&scope_path, &original_scope).expect("restore persisted scope");

        let mut without_external_unit = loaded.clone();
        without_external_unit.external_unit = None;
        let undeclared_err = check(
            cargo,
            campaign,
            &[&without_external_unit],
            CheckMode::Mutant {
                item: &without_external_unit,
                suites: SuiteExecution::Direct,
            },
            journal,
        )
        .expect_err("persisted external target without declared challenge scope must fail");
        assert!(matches!(
            undeclared_err,
            super::ExecutionError::InvalidPersistedSuiteScope {
                id,
                suite: super::SuiteClass::Unit,
            } if id.as_inner() == "ext-1"
        ));
    }

    /// Exercise worker-clone baseline verification, inventory drift rejection, and serialized mutant suites.
    fn assert_worker_and_mutant_checks(
        cargo: &Path,
        root: &Path,
        campaign: &Campaign,
        loaded: &Challenge,
        out: &Path,
        journal: &Journal,
    ) {
        check(
            cargo,
            campaign,
            &[loaded],
            CheckMode::WorkerBaseline,
            journal,
        )
        .expect("worker baseline verifies unmutated external target inventory and tests");
        let scope_path = out.join("ext-1.scope.json");
        let saved_scope = fs::read(&scope_path).expect("read saved scope");
        fs::write(
            &scope_path,
            br#"{"unit":[],"property":[],"unit_target":"unit","property_target":"property"}"#,
        )
        .expect("write drifted scope");
        let drift_err = check(
            cargo,
            campaign,
            &[loaded],
            CheckMode::WorkerBaseline,
            journal,
        )
        .expect_err("drifted worker baseline inventory must fail closed");
        assert!(matches!(
            drift_err,
            super::ExecutionError::WorkerBaselineInventoryMismatch { id } if id.as_inner() == "ext-1"
        ));
        fs::write(&scope_path, &saved_scope).expect("restore saved scope");
        assert_corrupted_scope_rejected(cargo, campaign, loaded, journal);
        // Apply mutant (`x > 0` => `true`), which leaves `x` unused under `[lints.rust] unused = "deny"`,
        // and confirm both external suites still compile and kill the mutant independently.
        fs::write(
            root.join("src/ops.rs"),
            "pub fn is_pos(x: i32) -> bool { true }\n",
        )
        .expect("mutated source");
        check(
            cargo,
            campaign,
            &[loaded],
            CheckMode::Mutant {
                item: loaded,
                suites: SuiteExecution::Serialized,
            },
            journal,
        )
        .expect("external mutant check");
        assert!(
            out.join(super::SUITE_EXEC_LOCK).exists(),
            "serialized worker execution must create suite-exec.lock"
        );
        let recorded: Observation = serde_json::from_slice(
            &fs::read(out.join("ext-1.json")).expect("recorded observation"),
        )
        .expect("parse observation");
        assert_eq!(
            recorded.evidence,
            CheckEvidence::Suites(super::UnitOutcome::Killed, super::PropertyOutcome::Killed)
        );
    }

    /// Exercise real Cargo builds and mutant execution against standalone external `tests/unit`
    /// and `tests/property` binaries when `src/` contains zero `#[cfg(test)]` modules.
    pub(super) fn external_blackbox_scenario() {
        use crate::checkout::GitTreeId;
        use crate::workspace::SourcePath;

        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().canonicalize().expect("canonical root");
        fs::create_dir_all(root.join("src")).expect("src");
        fs::create_dir_all(root.join("tests/unit")).expect("tests/unit");
        fs::create_dir_all(root.join("tests/property")).expect("tests/property");
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"ext_mut\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lints.rust]\nunused = \"deny\"\n",
        )
        .expect("Cargo.toml");
        fs::write(
            root.join("Cargo.lock"),
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"ext_mut\"\nversion = \"0.1.0\"\n",
        )
        .expect("Cargo.lock");
        fs::write(root.join("src/lib.rs"), "pub mod ops;\n").expect("src/lib.rs");
        let original_src = "pub fn is_pos(x: i32) -> bool { x > 0 }\n";
        fs::write(root.join("src/ops.rs"), original_src).expect("src/ops.rs");
        fs::write(root.join("tests/unit/main.rs"), "mod ops;\n").expect("tests/unit/main.rs");
        fs::write(
            root.join("tests/unit/ops.rs"),
            "mod is_pos { #[test] fn boundary() { assert!(!ext_mut::ops::is_pos(0)); assert!(ext_mut::ops::is_pos(1)); } }\n",
        )
        .expect("tests/unit/ops.rs");
        fs::write(root.join("tests/property/main.rs"), "mod ops;\n")
            .expect("tests/property/main.rs");
        fs::write(
            root.join("tests/property/ops.rs"),
            "mod is_pos { #[test] fn prop_boundary() { assert!(!ext_mut::ops::is_pos(0)); assert!(ext_mut::ops::is_pos(2)); } }\n",
        )
        .expect("tests/property/ops.rs");

        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        let tree = GitTreeId::try_new(git(&root, &["write-tree"])).expect("tree ID");
        let start = original_src.find("x > 0").expect("expression");
        let end = start.checked_add("x > 0".len()).expect("expression end");
        let item = Challenge {
            candidate: Candidate {
                id: MutantId::try_new("ext-1".to_owned()).expect("mutant ID"),
                campaign: MutationCampaign::Rust,
                package: PackageName::try_new("ext_mut".to_owned()).expect("valid fixture package"),
                file: SourcePath::try_new("src/ops.rs".to_owned()).expect("path"),
                function: Some("ops::is_pos".into()),
                substitution: fixture_substitution(start, end, "x > 0", "true"),
            },
            external_property: Some(ExternalSuiteScope::new(BTreeSet::from([
                TestPrefix::try_new(String::from("ops::proptests::is_pos::")).expect("prefix"),
                TestPrefix::try_new(String::from("ops::is_pos::")).expect("prefix"),
            ]))),
            external_unit: Some(ExternalSuiteScope::new(BTreeSet::from([
                TestPrefix::try_new(String::from("ops::tests::is_pos::")).expect("prefix"),
                TestPrefix::try_new(String::from("ops::is_pos::")).expect("prefix"),
            ]))),
            target_kind: super::TargetKind::Lib,
            target_name: TargetName::try_new("ext_mut".to_owned()).expect("valid fixture target"),
            unit_prefixes: vec![
                TestPrefix::try_new(String::from("ops::tests::is_pos::")).expect("prefix"),
            ],
            property_prefixes: vec![
                TestPrefix::try_new(String::from("ops::proptests::is_pos::")).expect("prefix"),
            ],
            verus_verified: false,
        };
        let out = root.join("run-ext");
        fs::create_dir_all(&out).expect("run dir");
        let journal = Journal::create(&out, &tree).expect("journal");
        let campaign = round_trip_external_campaign(
            &out,
            &Campaign {
                root: root.clone(),
                tree,
                output: out.clone(),
                selected: vec![item],
            },
        );
        let loaded = campaign.selected.first().expect("loaded challenge");
        let cargo = Path::new("cargo");
        check(
            cargo,
            &campaign,
            &[loaded],
            CheckMode::FullBaseline,
            &journal,
        )
        .expect("external baseline");
        assert_worker_and_mutant_checks(cargo, &root, &campaign, loaded, &out, &journal);
    }

    /// Return whether `pid` has exited (either reaped with `ESRCH` or a zombie `Z` under a
    /// non-reaping container PID 1). Never treats empty stdout from a failed `/bin/ps` as exited.
    pub(super) fn process_terminated(pid: Pid) -> bool {
        use rustix::io::Errno;
        use rustix::process::test_kill_process;

        if test_kill_process(pid) == Err(Errno::SRCH) {
            return true;
        }
        let is_zombie = Command::new("/bin/ps")
            .args(["-o", "state=", "-p", &pid.as_raw_nonzero().to_string()])
            .output()
            .is_ok_and(|out| {
                out.status.success() && String::from_utf8_lossy(&out.stdout).trim().starts_with('Z')
            });
        is_zombie || test_kill_process(pid) == Err(Errno::SRCH)
    }

    /// Poll briefly until a `SIGKILL`-terminated descendant is reaped or transitions to zombie `Z`.
    pub(super) fn wait_for_terminated_descendant(pid: Pid) -> bool {
        use core::time::Duration;
        use std::thread;
        use std::time::Instant;

        let started = Instant::now();
        while !process_terminated(pid) && started.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        process_terminated(pid)
    }

    #[test]
    #[ignore = "invoked in a subprocess by SIGTERM forwarding tests"]
    fn assert_run_with_timeout_forwards_sigterm_to_process_group() {
        use super::{CheckoutError, ExecutionError, run_with_timeout};
        use crate::checkout::arm_interrupts;
        use core::sync::atomic::Ordering;
        use core::time::Duration;
        use rustix::io::Errno;
        use rustix::process::{Pid, test_kill_process};
        use std::process;
        use std::thread;
        use std::time::Instant;

        let latched = arm_interrupts().expect("register interrupt handler");
        let dir = tempfile::tempdir().expect("sigterm tempdir");
        let parent_file = dir.path().join("parent.pid");
        let grand_file = dir.path().join("grand.pid");
        let parent_watch = parent_file.clone();
        let grand_watch = grand_file.clone();
        let self_pid = process::id().to_string();
        let started = Instant::now();
        let outcome = thread::scope(|scope| {
            let sender = scope.spawn(move || {
                let wait_start = Instant::now();
                while (!parent_watch.exists() || !grand_watch.exists())
                    && wait_start.elapsed() < Duration::from_secs(4)
                {
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    parent_watch.exists() && grand_watch.exists(),
                    "test child and grandchild spawned before SIGTERM",
                );
                assert!(
                    Command::new("/bin/kill")
                        .args(["-TERM", &self_pid])
                        .status()
                        .expect("send SIGTERM")
                        .success()
                );
                let latch_start = Instant::now();
                while !latched.load(Ordering::Acquire)
                    && latch_start.elapsed() < Duration::from_secs(1)
                {
                    thread::yield_now();
                }
            });
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                "printf '%s' \"$$\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; \
                 sleep 30 & g=$!; \
                 printf '%s' \"$g\" > \"$2.tmp\" && mv \"$2.tmp\" \"$2\"; \
                 wait",
                "_",
            ])
            .arg(&parent_file)
            .arg(&grand_file);
            let res = run_with_timeout(&mut cmd, Duration::from_secs(10));
            sender.join().expect("signal sender thread");
            res
        });
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "SIGTERM must abort run_with_timeout promptly",
        );
        assert!(matches!(
            outcome,
            Err(ExecutionError::Checkout(CheckoutError::Interrupted))
        ));
        let parent_pid = Pid::from_raw(
            fs::read_to_string(&parent_file)
                .expect("parent pid")
                .trim()
                .parse::<i32>()
                .expect("valid parent pid"),
        )
        .expect("positive parent pid");
        let grand_pid = Pid::from_raw(
            fs::read_to_string(&grand_file)
                .expect("grand pid")
                .trim()
                .parse::<i32>()
                .expect("valid grand pid"),
        )
        .expect("positive grand pid");
        assert_eq!(test_kill_process(parent_pid), Err(Errno::SRCH));
        assert!(wait_for_terminated_descendant(grand_pid));
    }

    /// Arm the process-wide interrupt handler, send `SIGTERM` to self, and wait until latched.
    fn latch_real_sigterm() {
        use crate::checkout::arm_interrupts;
        use core::sync::atomic::Ordering;
        use core::time::Duration;
        use std::process;
        use std::thread;
        use std::time::Instant;

        let latched = arm_interrupts().expect("register interrupt handler");
        assert!(
            Command::new("/bin/kill")
                .args(["-TERM", &process::id().to_string()])
                .status()
                .expect("send SIGTERM")
                .success()
        );
        let started = Instant::now();
        while !latched.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(2) {
            thread::yield_now();
        }
        assert!(
            latched.load(Ordering::Acquire),
            "SIGTERM must latch INTERRUPTED"
        );
    }

    /// Execute one ignored subprocess probe test and assert it passed cleanly.
    pub(super) fn run_ignored_probe(probe: &str) {
        use std::env;

        let out = Command::new(env::current_exe().expect("test binary"))
            .args(["--exact", probe, "--ignored", "--test-threads=1"])
            .output()
            .expect("run ignored SIGTERM probe");
        assert!(
            out.status.success(),
            "probe {probe} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }

    #[test]
    #[ignore = "invoked in a subprocess by run_build SIGTERM forwarding tests"]
    fn assert_run_build_forwards_sigterm() {
        use super::{CheckoutError, ExecutionError, run_build};
        use crate::checkout::GitTreeId;

        latch_real_sigterm();
        let dir = tempfile::tempdir().expect("tempdir");
        let tree = GitTreeId::try_new("0".repeat(40)).expect("tree");
        let journal = Journal::create(dir.path(), &tree).expect("journal");
        let marker = dir.path().join("build-ran");
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", ": > \"$1\"", "_"]).arg(&marker);
        let err = run_build(&mut cmd, &journal, None)
            .expect_err("real SIGTERM must abort production run_build");
        assert!(matches!(
            err,
            ExecutionError::Checkout(CheckoutError::Interrupted)
        ));
        assert!(!marker.exists());
    }

    #[test]
    #[ignore = "invoked in a subprocess by listing SIGTERM forwarding tests"]
    fn assert_listing_forwards_sigterm() {
        use super::{Binary, CheckoutError, ExecutionError, listing};
        use crate::test_support::write_test_executable;
        use std::ffi::OsString;

        latch_real_sigterm();
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("list-ran");
        let script = dir.path().join("fake-libtest");
        write_test_executable(&script, &format!("#!/bin/sh\n: > '{}'\n", marker.display()))
            .expect("script");
        let binary = Binary {
            path: script,
            package: dir.path().to_path_buf(),
            library_path: OsString::new(),
            cargo_env: Vec::new(),
        };
        let err = listing(&binary).expect_err("real SIGTERM must abort production listing");
        assert!(matches!(
            err,
            ExecutionError::Checkout(CheckoutError::Interrupted)
        ));
        assert!(!marker.exists());
    }

    /// Construct a minimal Git repository, policy file, campaign, and challenge for equivalence
    /// wrapper SIGTERM probes.
    fn equivalent_probe_fixture(
        dir: &Path,
        cargo_marker: &Path,
    ) -> (super::PathBuf, Campaign, Challenge) {
        use crate::checkout::GitTreeId;
        use crate::test_support::write_test_executable;
        use crate::workspace::SourcePath;

        fs::create_dir_all(dir.join("src")).expect("src");
        fs::create_dir_all(dir.join("evidence")).expect("evidence");
        fs::write(dir.join("Cargo.toml"), "[package]\nname = 'subject'\n").expect("Cargo.toml");
        fs::write(dir.join("src/lib.rs"), "prefix abc suffix").expect("src/lib.rs");
        git(dir, &["init", "--quiet"]);
        let blob = git(dir, &["hash-object", "--no-filters", "--", "src/lib.rs"]);
        let policy = format!(
            "[[equivalent]]\nid='M1'\nfile='src/lib.rs'\nsource_blob='{blob}'\nstart=7\noriginal='abc'\nreplacement='aXc'\njustification='probe justification'\nlint='clippy::bool_comparison'\n"
        );
        fs::write(dir.join(".rti-equivalents.toml"), policy).expect("policy");
        git(dir, &["add", "."]);
        let tree = GitTreeId::try_new(git(dir, &["write-tree"])).expect("tree");
        let fake_cargo = dir.join("fake-cargo");
        write_test_executable(
            &fake_cargo,
            &format!("#!/bin/sh\n: > '{}'\nexit 1\n", cargo_marker.display()),
        )
        .expect("fake cargo");
        let start: usize = 7;
        let end: usize = 10;
        let challenge = Challenge {
            candidate: Candidate {
                id: MutantId::try_new(String::from("M1")).expect("id"),
                campaign: MutationCampaign::Rust,
                package: PackageName::try_new(String::from("subject")).expect("pkg"),
                file: SourcePath::try_new(String::from("src/lib.rs")).expect("path"),
                function: Some(String::from("f")),
                substitution: fixture_substitution(start, end, "abc", "aXc"),
            },
            external_property: None,
            external_unit: None,
            target_kind: super::TargetKind::Lib,
            target_name: TargetName::try_new(String::from("subject")).expect("target"),
            unit_prefixes: Vec::new(),
            property_prefixes: Vec::new(),
            verus_verified: false,
        };
        let campaign = Campaign {
            root: dir.to_path_buf(),
            tree,
            output: dir.join("evidence"),
            selected: vec![challenge.clone()],
        };
        (fake_cargo, campaign, challenge)
    }

    #[test]
    #[ignore = "invoked in a subprocess by baseline_equivalent SIGTERM forwarding tests"]
    fn assert_baseline_equivalent_forwards_sigterm() {
        use super::{CheckoutError, ExecutionError, baseline_equivalent};
        use crate::equivalent::EquivalentError;

        latch_real_sigterm();
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("cargo-ran");
        let (cargo, campaign, challenge) = equivalent_probe_fixture(dir.path(), &marker);
        let err = baseline_equivalent(&cargo, &campaign, &challenge)
            .expect_err("real SIGTERM must abort production baseline_equivalent");
        assert!(matches!(
            err,
            ExecutionError::Equivalent(EquivalentError::Checkout(CheckoutError::Interrupted))
        ));
        assert!(!marker.exists());
    }

    #[test]
    #[ignore = "invoked in a subprocess by check_equivalent SIGTERM forwarding tests"]
    fn assert_check_equivalent_forwards_sigterm() {
        use super::{CheckoutError, ExecutionError, check_equivalent};
        use crate::equivalent::EquivalentError;

        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("cargo-ran");
        let (cargo, campaign, challenge) = equivalent_probe_fixture(dir.path(), &marker);
        let policy_blob = git(
            dir.path(),
            &["hash-object", "--no-filters", "--", ".rti-equivalents.toml"],
        );
        let baseline_json = serde_json::json!({
            "package_id": "subject-id",
            "configuration": {
                "policy_blob": policy_blob,
                "dylint_library_blob": null,
                "cargo_arguments": [
                    "clippy",
                    "--locked",
                    "--message-format=json",
                    "-p",
                    "subject",
                    "--lib",
                    "--",
                    "-D",
                    "clippy::bool_comparison",
                    "--remap-path-scope=macro,debuginfo,coverage,object"
                ]
            }
        });
        fs::write(
            campaign.output.join("M1.policy-original.json"),
            serde_json::to_vec(&baseline_json).expect("serialize baseline"),
        )
        .expect("write baseline receipt");
        fs::write(dir.path().join("src/lib.rs"), "prefix aXc suffix").expect("apply mutation");
        latch_real_sigterm();
        let err = check_equivalent(&cargo, &campaign, &challenge)
            .expect_err("real SIGTERM must abort production check_equivalent");
        assert!(matches!(
            err,
            ExecutionError::Equivalent(EquivalentError::Checkout(CheckoutError::Interrupted))
        ));
        assert!(!marker.exists());
    }

    #[test]
    #[ignore = "invoked in a subprocess by acquire_suite_lock SIGTERM forwarding tests"]
    fn assert_acquire_suite_lock_forwards_sigterm() {
        use super::{CheckoutError, ExecutionError, acquire_suite_lock};

        latch_real_sigterm();
        let dir = tempfile::tempdir().expect("tempdir");
        let err = acquire_suite_lock(dir.path())
            .expect_err("real SIGTERM must abort production acquire_suite_lock");
        assert!(matches!(
            err,
            ExecutionError::Checkout(CheckoutError::Interrupted)
        ));
    }
}

#[cfg(test)]
mod tests {
    //! Deterministic libtest protocol scenarios.
    mod check {
        //! The same applied mutant supplies both independent process verdicts.
        #![expect(
            clippy::expect_used,
            reason = "fixed positive timeout and temp fixture paths are deterministic"
        )]
        use super::super::test_support::executable;
        use super::super::{
            Binary, ExecutionError, baseline_tests_with_timeout, suite_with_timeout,
        };
        use crate::selection::TestName;
        use core::num::NonZeroU64;
        use serde_json::json;
        use std::collections::BTreeSet;
        use std::ffi::OsString;

        #[test]
        fn independent_results() {
            super::super::test_support::scenario("positive");
        }

        #[test]
        fn independent_results_from_external_test_targets() {
            super::super::test_support::external_blackbox_scenario();
        }

        #[test]
        fn suite_execution_distinguishes_passed_assertion_and_timeout_receipts() {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path();
            let fake_bin = root.join("fake-libtest");
            executable(
                &fake_bin,
                "#!/bin/sh\n\
                 case \"$2\" in\n\
                   m::tests::f::passes)\n\
                     printf 'running 1 test\\ntest m::tests::f::passes ... ok\\n\\nsuccesses:\\n    m::tests::f::passes\\n\\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\\n'\n\
                     exit 0\n\
                     ;;\n\
                   m::tests::f::kills)\n\
                     printf 'running 1 test\\ntest m::tests::f::kills ... FAILED\\n\\nfailures:\\n    m::tests::f::kills\\n\\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\\n'\n\
                     exit 101\n\
                     ;;\n\
                   m::tests::f::hangs)\n\
                     exec sleep 5\n\
                     ;;\n\
                 esac\n",
            );
            let binary = Binary {
                path: fake_bin,
                package: root.to_path_buf(),
                library_path: OsString::new(),
                cargo_env: Vec::new(),
            };
            let ten_secs = NonZeroU64::new(10).expect("10 > 0");
            let one_sec = NonZeroU64::new(1).expect("1 > 0");
            let one_u64: u64 = 1;
            let tn = |raw: &str| TestName::try_new(raw.to_owned()).expect("valid test name");

            let passed = suite_with_timeout(
                &binary,
                &BTreeSet::from([tn("m::tests::f::passes")]),
                &root.join("pass.log"),
                ten_secs,
            )
            .expect("passing suite");
            assert_eq!(
                serde_json::to_value(&passed).ok(),
                Some(json!({
                    "tests_run": ["m::tests::f::passes"],
                    "failure": null,
                }))
            );

            let assertion = suite_with_timeout(
                &binary,
                &BTreeSet::from([tn("m::tests::f::kills")]),
                &root.join("fail.log"),
                ten_secs,
            )
            .expect("failing suite");
            assert_eq!(
                serde_json::to_value(&assertion).ok(),
                Some(json!({
                    "tests_run": ["m::tests::f::kills"],
                    "failure": {
                        "kind": "assertion_failed",
                        "test": "m::tests::f::kills",
                    },
                }))
            );

            let timeout = suite_with_timeout(
                &binary,
                &BTreeSet::from([tn("m::tests::f::hangs")]),
                &root.join("timeout.log"),
                one_sec,
            )
            .expect("timed-out suite");
            assert_eq!(
                serde_json::to_value(&timeout).ok(),
                Some(json!({
                    "tests_run": ["m::tests::f::hangs"],
                    "failure": {
                        "kind": "timed_out",
                        "limit_secs": one_u64,
                        "test": "m::tests::f::hangs",
                    },
                }))
            );

            // Slow unmutated baseline test must fail closed under per-test timeout.
            let baseline_err = baseline_tests_with_timeout(
                &binary,
                &BTreeSet::from([tn("m::tests::f::hangs")]),
                one_sec,
            )
            .expect_err("slow baseline test must fail closed on timeout");
            assert!(matches!(
                &baseline_err,
                ExecutionError::BaselineTestsFailed {
                    stdout,
                    stderr: _stderr
                } if stdout.contains("timed out")
            ));
        }

        #[test]
        fn run_with_timeout_kills_process_group_and_reaps_on_timeout() {
            use core::time::Duration;
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::fs;
            use std::process::Command;
            use std::time::Instant;

            let mut fast = Command::new("/bin/sh");
            fast.args(["-c", "printf out-ok; printf err-ok >&2"]);
            let output = super::super::run_with_timeout(&mut fast, Duration::from_secs(5))
                .expect("fast command succeeds")
                .expect("fast command exits before timeout");
            assert!(output.status.success());
            assert_eq!(output.stdout, b"out-ok");
            assert_eq!(output.stderr, b"err-ok");

            let mut missing = Command::new("/nonexistent-rti-harness-binary");
            let spawn_err = super::super::run_with_timeout(&mut missing, Duration::from_secs(5))
                .expect_err("missing binary must return Io error");
            assert!(matches!(spawn_err, ExecutionError::Io(_)));

            // Grandchild inheriting stdout/stderr must also be terminated on timeout.
            let dir = tempfile::tempdir().expect("tempdir");
            let parent_pid_file = dir.path().join("parent.pid");
            let grand_pid_file = dir.path().join("grand.pid");
            let mut hanging = Command::new("/bin/sh");
            hanging
                .args([
                    "-c",
                    "printf '%s' \"$$\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; \
                     sleep 30 & g=$!; \
                     printf '%s' \"$g\" > \"$2.tmp\" && mv \"$2.tmp\" \"$2\"; \
                     printf 'ready\\n'; wait",
                    "_",
                ])
                .arg(&parent_pid_file)
                .arg(&grand_pid_file);
            let started = Instant::now();
            let timed_out =
                super::super::run_with_timeout(&mut hanging, Duration::from_millis(500))
                    .expect("timeout run succeeds");
            assert!(timed_out.is_none());
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "timeout with grandchild holding stdio must not hang for 30s",
            );
            let parent_pid = Pid::from_raw(
                fs::read_to_string(&parent_pid_file)
                    .expect("parent PID file written atomically")
                    .trim()
                    .parse::<i32>()
                    .expect("valid parent PID"),
            )
            .expect("positive parent PID");
            let grand_pid = Pid::from_raw(
                fs::read_to_string(&grand_pid_file)
                    .expect("grandchild PID file written atomically")
                    .trim()
                    .parse::<i32>()
                    .expect("valid grandchild PID"),
            )
            .expect("positive grandchild PID");
            assert_eq!(test_kill_process(parent_pid), Err(Errno::SRCH));
            assert!(super::super::test_support::wait_for_terminated_descendant(
                grand_pid
            ));
        }

        #[test]
        fn run_with_timeout_kills_process_group_on_poll_error() {
            use core::sync::atomic::AtomicBool;
            use core::time::Duration;
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::fs;
            use std::io;
            use std::process::Command;
            use std::thread;
            use std::time::Instant;

            let unlatched = AtomicBool::new(false);
            let dir = tempfile::tempdir().expect("tempdir");
            let grand_pid_file = dir.path().join("poll-grand.pid");
            let mut live = Command::new("/bin/sh");
            live.args([
                "-c",
                "sleep 30 & g=$!; printf '%s' \"$g\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; wait",
                "_",
            ])
            .arg(&grand_pid_file);
            let mut child_pid_raw = None;
            let started = Instant::now();
            let err = super::super::run_with_timeout_with_poll(
                &mut live,
                Duration::from_secs(5),
                &unlatched,
                |child| {
                    let wait_ready = Instant::now();
                    while !grand_pid_file.exists() && wait_ready.elapsed() < Duration::from_secs(4)
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    assert!(
                        grand_pid_file.exists(),
                        "grandchild spawned before poll error"
                    );
                    child_pid_raw = Some(child.id());
                    Err(io::Error::other("poll failed"))
                },
            )
            .expect_err("injected poll error must propagate");
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "poll error must kill process group promptly",
            );
            assert!(matches!(
                &err,
                ExecutionError::Io(io_err) if io_err.to_string() == "poll failed"
            ));
            let parent_pid = Pid::from_raw(
                i32::try_from(child_pid_raw.expect("poll observed child")).expect("pid fits i32"),
            )
            .expect("positive parent PID");
            let grand_pid = Pid::from_raw(
                fs::read_to_string(&grand_pid_file)
                    .expect("grandchild PID file")
                    .trim()
                    .parse::<i32>()
                    .expect("valid grandchild PID"),
            )
            .expect("positive grandchild PID");
            assert_eq!(test_kill_process(parent_pid), Err(Errno::SRCH));
            assert!(super::super::test_support::wait_for_terminated_descendant(
                grand_pid
            ));
        }

        #[test]
        fn run_with_timeout_skips_signal_and_stdio_wait_on_echild() {
            use core::sync::atomic::AtomicBool;
            use core::time::Duration;
            use rustix::io::Errno;
            use rustix::process::{Pid, WaitOptions, test_kill_process, waitpid};
            use std::fs;
            use std::io::{self, pipe};
            use std::process::{Command, Stdio};
            use std::thread;
            use std::time::Instant;

            const EXIT_OK: i32 = 0;

            let unlatched = AtomicBool::new(false);
            let dir = tempfile::tempdir().expect("tempdir");
            let echild_ready = dir.path().join("echild-ready");
            let echild_marker = dir.path().join("echild-term");
            let grand_file = dir.path().join("echild-grand.pid");
            let grand_ready = dir.path().join("echild-grand.ready");
            // Duplicate fd 0 onto fd 3 before backgrounding so POSIX /bin/sh does not redirect
            // the background `cat` to /dev/null; dropping write_end terminates it cleanly.
            let (read_end, write_end) = pipe().expect("create owned pipe");
            let mut echild_cmd = Command::new("/bin/sh");
            echild_cmd
                .args([
                    "-c",
                    "trap 'printf term > \"$2\"; exit 9' TERM; \
                     exec 3<&0; ( : > \"$4\"; exec cat <&3 ) & g=$!; \
                     printf '%s' \"$g\" > \"$3.tmp\" && mv \"$3.tmp\" \"$3\"; \
                     : > \"$1\"; sleep 0.12",
                    "_",
                ])
                .arg(&echild_ready)
                .arg(&echild_marker)
                .arg(&grand_file)
                .arg(&grand_ready);
            let mut echild_pid_raw = None;
            let mut poll_returned_at = None;
            let echild_err = super::super::run_with_timeout_with_stdin(
                &mut echild_cmd,
                Stdio::from(read_end),
                Duration::from_secs(5),
                &unlatched,
                |child| {
                    let wait_ready = Instant::now();
                    while (!echild_ready.exists() || !grand_file.exists() || !grand_ready.exists())
                        && wait_ready.elapsed() < Duration::from_secs(4)
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    assert!(
                        echild_ready.exists() && grand_file.exists() && grand_ready.exists(),
                        "echild fixture armed trap and live pipe-backed cat"
                    );
                    echild_pid_raw = Some(child.id());
                    poll_returned_at = Some(Instant::now());
                    Err(io::Error::from_raw_os_error(Errno::CHILD.raw_os_error()))
                },
            )
            .expect_err("ECHILD must propagate");
            let echild_return_elapsed = poll_returned_at.expect("poll ran").elapsed();
            assert!(
                echild_return_elapsed < Duration::from_millis(500),
                "ECHILD must not block waiting for grandchild holding stdout/stderr",
            );
            assert!(matches!(
                &echild_err,
                ExecutionError::Io(io_err)
                    if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
            ));
            let grand_pid = Pid::from_raw(
                fs::read_to_string(&grand_file)
                    .expect("grand pid")
                    .trim()
                    .parse::<i32>()
                    .expect("valid grand pid"),
            )
            .expect("positive grand pid");
            assert_eq!(test_kill_process(grand_pid), Ok(()));
            assert!(
                !super::super::test_support::process_terminated(grand_pid),
                "grandchild holding stdout/stderr must remain alive (non-zombie) on ECHILD",
            );
            let unowned_pid = Pid::from_raw(
                i32::try_from(echild_pid_raw.expect("poll saw echild")).expect("pid fits i32"),
            )
            .expect("positive pid");
            let (_reaped_pid, status) = waitpid(Some(unowned_pid), WaitOptions::empty())
                .expect("reap un-signaled echild fixture")
                .expect("child exited cleanly");
            drop(write_end);
            assert!(super::super::test_support::wait_for_terminated_descendant(
                grand_pid
            ));
            assert_eq!(status.exit_status(), Some(EXIT_OK));
            assert!(!echild_marker.exists(), "ECHILD must not kill the process");
        }

        #[test]
        fn run_with_timeout_rechecks_interrupt_and_echild_before_signaling() {
            use crate::checkout::CheckoutError;
            use core::sync::atomic::{AtomicBool, Ordering};
            use core::time::Duration;
            use rustix::io::Errno;
            use rustix::process::{Pid, WaitOptions, waitpid};
            use std::io;
            use std::process::Command;
            use std::thread;
            use std::time::Instant;

            const EXIT_OK: i32 = 0;

            let dir = tempfile::tempdir().expect("tempdir");

            // 1. Interrupt arriving after ECHILD ownership loss must NOT signal the unowned PID.
            let ready = dir.path().join("int-echild-ready");
            let marker = dir.path().join("int-echild-term");
            let flag = AtomicBool::new(false);
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                "trap 'printf term > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.12",
                "_",
            ])
            .arg(&ready)
            .arg(&marker);
            let mut pid_raw = None;
            let mut first = true;
            let err = super::super::run_with_timeout_with_poll(
                &mut cmd,
                Duration::from_secs(5),
                &flag,
                |child| {
                    if first {
                        first = false;
                        let wait_ready = Instant::now();
                        while !ready.exists() && wait_ready.elapsed() < Duration::from_secs(4) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        pid_raw = Some(child.id());
                        flag.store(true, Ordering::Release);
                        Ok(false)
                    } else {
                        Err(io::Error::from_raw_os_error(Errno::CHILD.raw_os_error()))
                    }
                },
            )
            .expect_err("interrupt with ECHILD must return Interrupted");
            assert!(matches!(
                err,
                ExecutionError::Checkout(CheckoutError::Interrupted)
            ));
            let unowned_pid = Pid::from_raw(
                i32::try_from(pid_raw.expect("poll observed child")).expect("pid fits i32"),
            )
            .expect("positive pid");
            let (_reaped, status) = waitpid(Some(unowned_pid), WaitOptions::empty())
                .expect("reap un-signaled child")
                .expect("child exited cleanly");
            assert_eq!(status.exit_status(), Some(EXIT_OK));
            assert!(!marker.exists(), "interrupt after ECHILD must not signal");

            // 2. Interrupt latched during poll returning Ok(true) must return Interrupted, not Ok(Some).
            let exit_flag = AtomicBool::new(false);
            let mut fast = Command::new("/bin/sh");
            fast.args(["-c", "exit 0"]);
            let exit_err = super::super::run_with_timeout_with_poll(
                &mut fast,
                Duration::from_secs(5),
                &exit_flag,
                |_| {
                    exit_flag.store(true, Ordering::Release);
                    Ok(true)
                },
            )
            .expect_err("interrupt latched before Exited must return Interrupted");
            assert!(matches!(
                exit_err,
                ExecutionError::Checkout(CheckoutError::Interrupted)
            ));

            // 3. Interrupt latched during poll right at timeout expiry must return Interrupted, not Ok(None).
            let timeout_flag = AtomicBool::new(false);
            let mut sleeper = Command::new("/bin/sh");
            sleeper.args(["-c", "sleep 30"]);
            let timeout_err = super::super::run_with_timeout_with_poll(
                &mut sleeper,
                Duration::ZERO,
                &timeout_flag,
                |_| {
                    timeout_flag.store(true, Ordering::Release);
                    Ok(false)
                },
            )
            .expect_err("interrupt latched before TimedOut must return Interrupted");
            assert!(matches!(
                timeout_err,
                ExecutionError::Checkout(CheckoutError::Interrupted)
            ));
        }

        #[test]
        fn run_with_timeout_forwards_interrupts_to_process_group() {
            use crate::checkout::CheckoutError;
            use core::sync::atomic::{AtomicBool, Ordering};
            use core::time::Duration;
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::env;
            use std::fs;
            use std::process::Command;
            use std::thread;
            use std::time::Instant;

            const PROBE: &str = "execution::harness::test_support::assert_run_with_timeout_forwards_sigterm_to_process_group";

            let dir = tempfile::tempdir().expect("tempdir");
            let pre_marker = dir.path().join("pre-spawn-marker");
            let latched = AtomicBool::new(true);
            let mut pre_cmd = Command::new("/bin/sh");
            pre_cmd.args(["-c", ": > \"$1\"", "_"]).arg(&pre_marker);
            let pre_err = super::super::run_with_timeout_with_poll(
                &mut pre_cmd,
                Duration::from_secs(5),
                &latched,
                super::super::child_exited_without_reaping,
            )
            .expect_err("pre-latched interrupt must fail closed");
            assert!(matches!(
                pre_err,
                ExecutionError::Checkout(CheckoutError::Interrupted)
            ));
            assert!(!pre_marker.exists());

            let parent_file = dir.path().join("int-parent.pid");
            let grand_file = dir.path().join("int-grand.pid");
            let int_flag = AtomicBool::new(false);
            let started = Instant::now();
            let int_err = thread::scope(|scope| {
                let flipper = scope.spawn(|| {
                    let wait_start = Instant::now();
                    while (!parent_file.exists() || !grand_file.exists())
                        && wait_start.elapsed() < Duration::from_secs(4)
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    int_flag.store(true, Ordering::Release);
                });
                let mut cmd = Command::new("/bin/sh");
                cmd.args([
                    "-c",
                    "printf '%s' \"$$\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; \
                     sleep 30 & g=$!; \
                     printf '%s' \"$g\" > \"$2.tmp\" && mv \"$2.tmp\" \"$2\"; \
                     wait",
                    "_",
                ])
                .arg(&parent_file)
                .arg(&grand_file);
                let res = super::super::run_with_timeout_with_poll(
                    &mut cmd,
                    Duration::from_secs(10),
                    &int_flag,
                    super::super::child_exited_without_reaping,
                );
                flipper.join().expect("interrupt flipper");
                res
            })
            .expect_err("mid-flight interrupt must propagate");
            assert!(started.elapsed() < Duration::from_secs(3));
            assert!(matches!(
                int_err,
                ExecutionError::Checkout(CheckoutError::Interrupted)
            ));
            let parent_pid = Pid::from_raw(
                fs::read_to_string(&parent_file)
                    .expect("parent pid")
                    .trim()
                    .parse::<i32>()
                    .expect("valid parent pid"),
            )
            .expect("positive parent pid");
            let grand_pid = Pid::from_raw(
                fs::read_to_string(&grand_file)
                    .expect("grand pid")
                    .trim()
                    .parse::<i32>()
                    .expect("valid grand pid"),
            )
            .expect("positive grand pid");
            assert_eq!(test_kill_process(parent_pid), Err(Errno::SRCH));
            assert!(super::super::test_support::wait_for_terminated_descendant(
                grand_pid
            ));

            let probe = Command::new(env::current_exe().expect("test binary"))
                .args(["--exact", PROBE, "--ignored"])
                .output()
                .expect("run SIGTERM forwarding probe");
            assert!(
                probe.status.success(),
                "SIGTERM forwarding probe failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&probe.stdout),
                String::from_utf8_lossy(&probe.stderr),
            );
            assert!(String::from_utf8_lossy(&probe.stdout).contains("1 passed"));
        }

        #[test]
        fn run_build_forwards_interrupts() {
            use super::super::run_build_with_interrupt;
            use crate::Journal;
            use crate::checkout::{CheckoutError, GitTreeId};
            use core::sync::atomic::AtomicBool;
            use std::process::Command;

            let dir = tempfile::tempdir().expect("tempdir");
            let tree = GitTreeId::try_new("0".repeat(40)).expect("tree id");
            let journal = Journal::create(dir.path(), &tree).expect("journal");
            let build_marker = dir.path().join("build-ran");
            let mut build_cmd = Command::new("/bin/sh");
            build_cmd.args(["-c", ": > \"$1\"", "_"]).arg(&build_marker);
            let build_err =
                run_build_with_interrupt(&mut build_cmd, &journal, None, &AtomicBool::new(true))
                    .expect_err("latched run_build must fail closed");
            assert!(matches!(
                build_err,
                ExecutionError::Checkout(CheckoutError::Interrupted)
            ));
            assert!(!build_marker.exists());

            let mut missing_cmd = Command::new("/nonexistent-rti-build-binary");
            let spawn_err =
                run_build_with_interrupt(&mut missing_cmd, &journal, None, &AtomicBool::new(false))
                    .expect_err("missing build executable must return Io");
            assert!(matches!(spawn_err, ExecutionError::Io(_)));

            super::super::test_support::run_ignored_probe(
                "execution::harness::test_support::assert_run_build_forwards_sigterm",
            );
        }

        #[test]
        fn listing_forwards_interrupts() {
            use super::super::{Binary, listing_with_interrupt};
            use crate::checkout::CheckoutError;
            use crate::test_support::write_test_executable;
            use core::sync::atomic::AtomicBool;
            use std::ffi::OsString;

            let dir = tempfile::tempdir().expect("tempdir");
            let list_marker = dir.path().join("list-ran");
            let script = dir.path().join("fake-libtest");
            write_test_executable(
                &script,
                &format!(
                    "#!/bin/sh\n: > '{}'\necho list-boom >&2\nexit 1\n",
                    list_marker.display()
                ),
            )
            .expect("write fake libtest");
            let binary = Binary {
                path: script,
                package: dir.path().to_path_buf(),
                library_path: OsString::new(),
                cargo_env: Vec::new(),
            };
            let list_int = listing_with_interrupt(&binary, &AtomicBool::new(true))
                .expect_err("latched listing must fail closed");
            assert!(matches!(
                list_int,
                ExecutionError::Checkout(CheckoutError::Interrupted)
            ));
            assert!(!list_marker.exists());

            let list_fail = listing_with_interrupt(&binary, &AtomicBool::new(false))
                .expect_err("failing listing executable must return TestListingFailed");
            assert!(matches!(
                &list_fail,
                ExecutionError::TestListingFailed { diagnostic } if diagnostic.contains("list-boom")
            ));
            assert!(list_marker.exists());

            super::super::test_support::run_ignored_probe(
                "execution::harness::test_support::assert_listing_forwards_sigterm",
            );
        }

        #[test]
        fn baseline_equivalent_forwards_sigterm() {
            super::super::test_support::run_ignored_probe(
                "execution::harness::test_support::assert_baseline_equivalent_forwards_sigterm",
            );
        }

        #[test]
        fn check_equivalent_forwards_sigterm() {
            super::super::test_support::run_ignored_probe(
                "execution::harness::test_support::assert_check_equivalent_forwards_sigterm",
            );
        }

        #[test]
        fn acquire_suite_lock_forwards_interrupts() {
            use super::super::acquire_suite_lock_with_interrupt;
            use crate::checkout::CheckoutError;
            use core::sync::atomic::{AtomicBool, Ordering};
            use core::time::Duration;
            use std::fs::OpenOptions;
            use std::thread;
            use std::time::Instant;

            let dir = tempfile::tempdir().expect("tempdir");
            let held = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.path().join("suite-exec.lock"))
                .expect("open lock");
            held.lock().expect("hold lock");
            let lock_flag = AtomicBool::new(false);
            let started = Instant::now();
            let lock_err = thread::scope(|scope| {
                let flipper = scope.spawn(|| {
                    thread::sleep(Duration::from_millis(30));
                    lock_flag.store(true, Ordering::Release);
                });
                let res = acquire_suite_lock_with_interrupt(dir.path(), &lock_flag);
                flipper.join().expect("flipper");
                res
            })
            .expect_err("contended lock must abort on interrupt");
            assert!(started.elapsed() < Duration::from_secs(2));
            assert!(matches!(
                lock_err,
                ExecutionError::Checkout(CheckoutError::Interrupted)
            ));
            drop(held);
            let acquired = acquire_suite_lock_with_interrupt(dir.path(), &AtomicBool::new(false))
                .expect("uncontended lock succeeds");
            drop(acquired);
            super::super::test_support::run_ignored_probe(
                "execution::harness::test_support::assert_acquire_suite_lock_forwards_sigterm",
            );
        }
    }

    mod has_result {
        //! Libtest result matching accepts only closed `LibtestStatus` outcomes.
        use super::super::{LibtestStatus, has_result};

        #[test]
        fn matches_footer_headings_and_inline_rows_for_closed_statuses() {
            let ok_footer = "running 1 test\ntest a::ok ... ok\n\nsuccesses:\n    a::ok\n";
            assert!(has_result(ok_footer, "a::ok", LibtestStatus::Ok));
            assert!(!has_result(ok_footer, "a::ok", LibtestStatus::Failed));

            let fail_footer = "running 1 test\ntest a::bad ... FAILED\n\nfailures:\n    a::bad\n";
            assert!(has_result(fail_footer, "a::bad", LibtestStatus::Failed));
            assert!(!has_result(fail_footer, "a::bad", LibtestStatus::Ok));

            let inline_panic = "running 1 test\ntest a::panic - should panic ... ok\n";
            assert!(has_result(inline_panic, "a::panic", LibtestStatus::Ok));
            assert!(!has_result(inline_panic, "a::panic", LibtestStatus::Failed));
        }
    }

    mod output_checked {
        //! Interruptible process-group subprocess execution and anonymous stdio capture.
        #![expect(
            clippy::expect_used,
            reason = "controlled shell fixtures must spawn and write PID files cleanly"
        )]

        use super::super::{SubprocessError, output_checked, output_checked_with_poll};
        use core::sync::atomic::{AtomicBool, Ordering};
        use core::time::Duration;
        use rustix::io::Errno;
        use rustix::process::{Pid, WaitOptions, test_kill_process, waitpid};
        use std::fs;
        use std::io::{self, pipe};
        use std::process::{Command, Stdio};
        use std::sync::mpsc;
        use std::thread;
        use std::time::Instant;

        #[test]
        fn delivers_immediate_eof_on_stdin() {
            // output_checked defaults stdin to Stdio::null() so /bin/cat sees immediate EOF
            // even if a caller configured an open pipe on Command; a bounded watchdog releases
            // the writer if that invariant ever regresses.
            let (null_read, null_write) = pipe().expect("pipe for null-stdin check");
            let (done_tx, done_rx) = mpsc::channel();
            let watchdog_timed_out = AtomicBool::new(false);
            let watchdog_flag = &watchdog_timed_out;
            let cat_started = Instant::now();
            let cat_out = thread::scope(|scope| {
                let watchdog = scope.spawn(move || {
                    let _writer = null_write;
                    if done_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                        watchdog_flag.store(true, Ordering::Release);
                    }
                });
                let mut cat_cmd = Command::new("/bin/cat");
                cat_cmd.stdin(Stdio::from(null_read));
                let res = output_checked(&mut cat_cmd, &AtomicBool::new(false));
                let _sent = done_tx.send(());
                watchdog.join().expect("eof watchdog");
                res
            })
            .expect("output_checked must deliver immediate EOF via Stdio::null()");
            assert!(!watchdog_timed_out.load(Ordering::Acquire));
            assert!(cat_started.elapsed() < Duration::from_secs(2));
            assert!(cat_out.status.success());
            assert_eq!(cat_out.stdout, b"");
        }

        #[test]
        fn interrupts_long_running_child_and_reaps_exiting_descendant_holding_stdout() {
            let dir = tempfile::tempdir().expect("tempdir");
            let pre_marker = dir.path().join("pre-spawn-marker");
            let mut pre_cmd = Command::new("/bin/sh");
            pre_cmd.args(["-c", ": > \"$1\"", "_"]).arg(&pre_marker);
            let pre_err = output_checked(&mut pre_cmd, &AtomicBool::new(true))
                .expect_err("pre-latched interrupt must fail closed");
            assert!(matches!(pre_err, SubprocessError::Interrupted));
            assert!(!pre_marker.exists());

            // Long-running sleep 30 child must be killed promptly (< 3s) on interrupt.
            let pid_file = dir.path().join("sleep.pid");
            let mid_flag = AtomicBool::new(false);
            let started = Instant::now();
            let mid_err = thread::scope(|scope| {
                let flipper = scope.spawn(|| {
                    let wait_start = Instant::now();
                    while !pid_file.exists() && wait_start.elapsed() < Duration::from_secs(4) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    mid_flag.store(true, Ordering::Release);
                });
                let mut cmd = Command::new("/bin/sh");
                cmd.args([
                    "-c",
                    "printf '%s' \"$$\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; sleep 30",
                    "_",
                ])
                .arg(&pid_file);
                let res = output_checked(&mut cmd, &mid_flag);
                flipper.join().expect("flipper");
                res
            })
            .expect_err("mid-run interrupt must kill sleep 30 promptly");
            assert!(started.elapsed() < Duration::from_secs(3));
            assert!(matches!(mid_err, SubprocessError::Interrupted));
            let sleep_pid = Pid::from_raw(
                fs::read_to_string(&pid_file)
                    .expect("sleep pid")
                    .trim()
                    .parse::<i32>()
                    .expect("valid pid"),
            )
            .expect("positive pid");
            assert_eq!(test_kill_process(sleep_pid), Err(Errno::SRCH));

            // Exiting child with a live pipe-backed descendant holding stdout open must not hang;
            // keeping write_end open across wait_for_terminated_descendant proves SIGKILL killed it.
            let (read_end, write_end) = pipe().expect("pipe");
            let grand_file = dir.path().join("desc.pid");
            let grand_ready = dir.path().join("desc.ready");
            let mut desc_cmd = Command::new("/bin/sh");
            desc_cmd
                .args([
                    "-c",
                    "exec 3<&0; ( : > \"$2\"; exec cat <&3 ) & g=$!; \
                     printf '%s' \"$g\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; \
                     while [ ! -f \"$2\" ]; do :; done; printf ok-out",
                    "_",
                ])
                .arg(&grand_file)
                .arg(&grand_ready);
            let exit_started = Instant::now();
            let out = super::super::output_checked_with_stdin(
                &mut desc_cmd,
                Stdio::from(read_end),
                &AtomicBool::new(false),
                super::super::child_exited_without_reaping,
            )
            .expect("exiting child with descendant holding stdout must complete promptly");
            assert!(exit_started.elapsed() < Duration::from_secs(2));
            assert!(out.status.success());
            assert_eq!(out.stdout, b"ok-out");
            let grand_pid = Pid::from_raw(
                fs::read_to_string(&grand_file)
                    .expect("grand pid")
                    .trim()
                    .parse::<i32>()
                    .expect("valid grand pid"),
            )
            .expect("positive grand pid");
            assert!(grand_ready.exists());
            assert!(super::super::test_support::wait_for_terminated_descendant(
                grand_pid
            ));
            drop(write_end);
        }

        #[test]
        fn handles_poll_errors_and_skips_signal_on_echild() {
            const EXIT_OK: i32 = 0;

            let unlatched = AtomicBool::new(false);
            let mut live = Command::new("/bin/sh");
            live.args(["-c", "sleep 30"]);
            let mut live_pid_raw = None;
            let err = output_checked_with_poll(&mut live, &unlatched, |child| {
                live_pid_raw = Some(child.id());
                Err(io::Error::other("poll boom"))
            })
            .expect_err("non-ECHILD poll error must propagate");
            assert!(matches!(err, SubprocessError::Io(_)));
            let live_pid = Pid::from_raw(
                i32::try_from(live_pid_raw.expect("saw child")).expect("pid fits i32"),
            )
            .expect("positive pid");
            assert_eq!(test_kill_process(live_pid), Err(Errno::SRCH));

            let dir = tempfile::tempdir().expect("tempdir");
            let ready = dir.path().join("ready");
            let marker = dir.path().join("term");
            let mut echild_cmd = Command::new("/bin/sh");
            echild_cmd
                .args([
                    "-c",
                    "trap 'printf term > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.1",
                    "_",
                ])
                .arg(&ready)
                .arg(&marker);
            let mut echild_pid_raw = None;
            let echild_err = output_checked_with_poll(&mut echild_cmd, &unlatched, |child| {
                let wait = Instant::now();
                while !ready.exists() && wait.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                echild_pid_raw = Some(child.id());
                Err(io::Error::from_raw_os_error(Errno::CHILD.raw_os_error()))
            })
            .expect_err("ECHILD must propagate");
            assert!(matches!(
                &echild_err,
                SubprocessError::Io(io_err)
                    if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
            ));
            let unowned_pid = Pid::from_raw(
                i32::try_from(echild_pid_raw.expect("saw echild")).expect("pid fits i32"),
            )
            .expect("positive pid");
            let (_reaped, status) = waitpid(Some(unowned_pid), WaitOptions::empty())
                .expect("reap echild")
                .expect("exited cleanly");
            assert_eq!(status.exit_status(), Some(EXIT_OK));
            assert!(!marker.exists());
        }
    }

    mod package_id {
        //! Resolve a single non-empty package identity via Cargo.
        #[test]
        fn resolves_and_validates_package_id() {
            super::super::test_support::package_id_contract("member");
        }
    }

    mod parse_optional_package_id {
        //! Validate optional Cargo artifact `package_id` JSON fields.
        use super::super::{
            ArtifactPackageIdError, PackageId, PackageIdError, parse_optional_package_id,
        };
        use serde_json::json;

        #[test]
        fn distinguishes_missing_invalid_and_valid() {
            assert_eq!(parse_optional_package_id(&json!({})), Ok(None));
            assert_eq!(
                parse_optional_package_id(&json!({"package_id": null})),
                Ok(None)
            );
            assert_eq!(
                parse_optional_package_id(&json!({"package_id": ""})),
                Err(ArtifactPackageIdError::Invalid(PackageIdError::Empty))
            );
            let numeric_id: u64 = 123;
            assert_eq!(
                parse_optional_package_id(&json!({"package_id": numeric_id})),
                Err(ArtifactPackageIdError::NonString)
            );
            assert_eq!(
                parse_optional_package_id(&json!({"package_id": "path+file:///demo#0.1.0"}))
                    .map(|opt| opt.map(PackageId::into_inner)),
                Ok(Some(String::from("path+file:///demo#0.1.0")))
            );
        }
    }

    mod result_body {
        //! Separate libtest's trailing summary line from preceding test output.
        use super::super::result_body;

        #[test]
        fn returns_preceding_body_when_final_line_starts_with_expected_prefix() {
            let output = "running 1 test\ntest a::b ... ok\n\ntest result: ok. 1 passed;\n\n";
            assert_eq!(
                result_body(output, "test result: ok."),
                Some("running 1 test\ntest a::b ... ok\n")
            );
        }

        #[test]
        fn rejects_mismatched_single_line_or_junk_prefixed_summary_lines() {
            let output = "running 1 test\ntest a::b ... ok\n\ntest result: ok. 1 passed;\n";
            assert_eq!(result_body(output, "test result: FAILED."), None);
            let junk_prefixed =
                "running 1 test\ntest a::b ... ok\n\njunk test result: ok. 1 passed;\n";
            assert_eq!(result_body(junk_prefixed, "test result: ok."), None);
            assert_eq!(
                result_body("test result: ok. 0 passed;", "test result: ok."),
                None
            );
            assert_eq!(result_body("", "test result: ok."), None);
        }
    }
}

#[cfg(test)]
mod proptests {
    //! Protocol properties independent of the selected function's name.
    mod check {
        //! Scope matching and subprocess timeout teardown remain exact across generated inputs.
        use crate::checkout::CheckoutError;
        use core::sync::atomic::{AtomicBool, Ordering};
        use core::time::Duration;
        use proptest::prelude::*;
        use rustix::io::Errno;
        use rustix::process::{Pid, WaitOptions, test_kill_process, waitpid};
        use std::env;
        use std::fs;
        use std::io::{self, pipe};
        use std::process::{Command, Stdio};
        use std::thread;
        use std::time::Instant;

        proptest! {
            #![proptest_config(super::super::super::test_support::cases(3))]
            #[test]
            fn owner_names(owner in "fn_[a-z][a-z0-9_]{0,6}") {
                super::super::test_support::scenario(&owner);
            }

            #[test]
            #[expect(
                clippy::expect_used,
                reason = "controlled shell timeout fixtures must spawn and write PID files cleanly"
            )]
            fn run_with_timeout_reaps_process_group_on_timeout_and_poll_error(
                token in "[a-z0-9]{2,8}",
            ) {
                const EXIT_OK: i32 = 0;

                let unlatched = AtomicBool::new(false);

                let mut fast = Command::new("/bin/sh");
                fast.args(["-c", "printf '%s' \"$1\"; printf '%s' \"$1\" >&2", "_", &token]);
                let output = super::super::run_with_timeout(&mut fast, Duration::from_secs(5))
                    .expect("fast command succeeds")
                    .expect("fast command exits before timeout");
                prop_assert!(output.status.success());
                prop_assert_eq!(output.stdout, token.as_bytes());
                prop_assert_eq!(output.stderr, token.as_bytes());

                let mut missing = Command::new(format!("/nonexistent-rti-harness-{token}"));
                let spawn_err =
                    super::super::run_with_timeout(&mut missing, Duration::from_secs(5));
                prop_assert!(matches!(spawn_err, Err(super::super::ExecutionError::Io(_))));

                let dir = tempfile::tempdir().expect("tempdir");
                let parent_file = dir.path().join("parent.pid");
                let grand_file = dir.path().join("grand.pid");
                let mut hanging = Command::new("/bin/sh");
                hanging
                    .args([
                        "-c",
                        "printf '%s' \"$$\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; \
                         sleep 30 & g=$!; \
                         printf '%s' \"$g\" > \"$2.tmp\" && mv \"$2.tmp\" \"$2\"; \
                         printf '%s\\n' \"$3\"; wait",
                        "_",
                    ])
                    .arg(&parent_file)
                    .arg(&grand_file)
                    .arg(&token);
                let started = Instant::now();
                let timed =
                    super::super::run_with_timeout(&mut hanging, Duration::from_millis(500))
                        .expect("timeout run succeeds");
                prop_assert!(timed.is_none());
                prop_assert!(started.elapsed() < Duration::from_secs(3));
                let parent_pid = Pid::from_raw(
                    fs::read_to_string(&parent_file)
                        .expect("parent pid")
                        .trim()
                        .parse::<i32>()
                        .expect("valid parent pid"),
                )
                .expect("positive parent pid");
                let grand_pid = Pid::from_raw(
                    fs::read_to_string(&grand_file)
                        .expect("grand pid")
                        .trim()
                        .parse::<i32>()
                        .expect("valid grand pid"),
                )
                .expect("positive grand pid");
                prop_assert_eq!(test_kill_process(parent_pid), Err(Errno::SRCH));
                prop_assert!(super::super::test_support::wait_for_terminated_descendant(
                    grand_pid
                ));

                // Injected non-ECHILD poll error kills process group and returns Io error.
                let poll_grand = dir.path().join("poll-grand.pid");
                let mut live = Command::new("/bin/sh");
                live.args([
                    "-c",
                    "sleep 30 & g=$!; printf '%s' \"$g\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; wait",
                    "_",
                ])
                .arg(&poll_grand);
                let mut live_pid_raw = None;
                let poll_started = Instant::now();
                let poll_err = super::super::run_with_timeout_with_poll(
                    &mut live,
                    Duration::from_secs(5),
                    &unlatched,
                    |child| {
                        let wait_ready = Instant::now();
                        while !poll_grand.exists() && wait_ready.elapsed() < Duration::from_secs(4)
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                        live_pid_raw = Some(child.id());
                        Err(io::Error::other("poll failed"))
                    },
                );
                prop_assert!(poll_started.elapsed() < Duration::from_secs(3));
                prop_assert!(matches!(poll_err, Err(super::super::ExecutionError::Io(_))));
                let live_pid = Pid::from_raw(
                    i32::try_from(live_pid_raw.expect("poll saw child")).expect("pid fits i32"),
                )
                .expect("positive pid");
                let live_grand = Pid::from_raw(
                    fs::read_to_string(&poll_grand)
                        .expect("poll grand pid")
                        .trim()
                        .parse::<i32>()
                        .expect("valid poll grand pid"),
                )
                .expect("positive poll grand pid");
                prop_assert_eq!(test_kill_process(live_pid), Err(Errno::SRCH));
                prop_assert!(super::super::test_support::wait_for_terminated_descendant(
                    live_grand
                ));

                // ECHILD propagates promptly without signaling the unowned PID or hanging on grandchild stdio.
                let echild_ready = dir.path().join("echild-ready");
                let echild_marker = dir.path().join("echild-term");
                let echild_grand_file = dir.path().join("echild-grand.pid");
                let echild_grand_ready = dir.path().join("echild-grand.ready");
                let (read_end, write_end) = pipe().expect("owned pipe");
                let mut echild_cmd = Command::new("/bin/sh");
                echild_cmd
                    .args([
                        "-c",
                        "trap 'printf term > \"$2\"; exit 9' TERM; \
                         exec 3<&0; ( : > \"$4\"; exec cat <&3 ) & g=$!; \
                         printf '%s' \"$g\" > \"$3.tmp\" && mv \"$3.tmp\" \"$3\"; \
                         : > \"$1\"; sleep 0.1",
                        "_",
                    ])
                    .arg(&echild_ready)
                    .arg(&echild_marker)
                    .arg(&echild_grand_file)
                    .arg(&echild_grand_ready);
                let mut echild_pid_raw = None;
                let mut poll_returned_at = None;
                let echild_res = super::super::run_with_timeout_with_stdin(
                    &mut echild_cmd,
                    Stdio::from(read_end),
                    Duration::from_secs(5),
                    &unlatched,
                    |child| {
                        let wait_ready = Instant::now();
                        while (!echild_ready.exists()
                            || !echild_grand_file.exists()
                            || !echild_grand_ready.exists())
                            && wait_ready.elapsed() < Duration::from_secs(4)
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                        echild_pid_raw = Some(child.id());
                        poll_returned_at = Some(Instant::now());
                        Err(io::Error::from_raw_os_error(Errno::CHILD.raw_os_error()))
                    },
                );
                let echild_return_elapsed = poll_returned_at.expect("poll ran").elapsed();
                prop_assert!(echild_return_elapsed < Duration::from_millis(500));
                let echild_grand_pid = Pid::from_raw(
                    fs::read_to_string(&echild_grand_file)
                        .expect("echild grand pid")
                        .trim()
                        .parse::<i32>()
                        .expect("valid echild grand pid"),
                )
                .expect("positive echild grand pid");
                prop_assert_eq!(test_kill_process(echild_grand_pid), Ok(()));
                prop_assert!(!super::super::test_support::process_terminated(
                    echild_grand_pid
                ));
                let unowned_pid = Pid::from_raw(
                    i32::try_from(echild_pid_raw.expect("poll saw echild")).expect("pid fits i32"),
                )
                .expect("positive pid");
                let (_reaped_pid, status) = waitpid(Some(unowned_pid), WaitOptions::empty())
                    .expect("reap echild test child")
                    .expect("child exited cleanly");
                drop(write_end);
                prop_assert!(super::super::test_support::wait_for_terminated_descendant(
                    echild_grand_pid
                ));
                let is_echild = matches!(
                    &echild_res,
                    Err(super::super::ExecutionError::Io(io_err))
                        if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                );
                prop_assert!(is_echild);
                prop_assert_eq!(status.exit_status(), Some(EXIT_OK));
                prop_assert!(!echild_marker.exists());
            }

            #[test]
            #[expect(
                clippy::expect_used,
                reason = "controlled interrupt fixtures must spawn and write PID files cleanly"
            )]
            fn run_with_timeout_forwards_interrupts_and_rechecks_races(
                token in "[a-z0-9]{2,8}",
            ) {
                const PROBE: &str = "execution::harness::test_support::assert_run_with_timeout_forwards_sigterm_to_process_group";
                const EXIT_OK: i32 = 0;

                let dir = tempfile::tempdir().expect("tempdir");
                let pre_marker = dir.path().join(format!("pre-{token}"));
                let latched = AtomicBool::new(true);
                let mut pre_cmd = Command::new("/bin/sh");
                pre_cmd.args(["-c", ": > \"$1\"", "_"]).arg(&pre_marker);
                let pre_res = super::super::run_with_timeout_with_poll(
                    &mut pre_cmd,
                    Duration::from_secs(5),
                    &latched,
                    super::super::child_exited_without_reaping,
                );
                let pre_int = matches!(
                    pre_res,
                    Err(super::super::ExecutionError::Checkout(
                        CheckoutError::Interrupted
                    ))
                );
                prop_assert!(pre_int);
                prop_assert!(!pre_marker.exists());

                // Interrupt + ECHILD skips signaling.
                let echild_ready = dir.path().join("ie-ready");
                let echild_marker = dir.path().join("ie-term");
                let ie_flag = AtomicBool::new(false);
                let mut ie_cmd = Command::new("/bin/sh");
                ie_cmd
                    .args([
                        "-c",
                        "trap 'printf term > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.1",
                        "_",
                    ])
                    .arg(&echild_ready)
                    .arg(&echild_marker);
                let mut ie_pid_raw = None;
                let mut first = true;
                let ie_res = super::super::run_with_timeout_with_poll(
                    &mut ie_cmd,
                    Duration::from_secs(5),
                    &ie_flag,
                    |child| {
                        if first {
                            first = false;
                            let wait = Instant::now();
                            while !echild_ready.exists() && wait.elapsed() < Duration::from_secs(4)
                            {
                                thread::sleep(Duration::from_millis(5));
                            }
                            ie_pid_raw = Some(child.id());
                            ie_flag.store(true, Ordering::Release);
                            Ok(false)
                        } else {
                            Err(io::Error::from_raw_os_error(Errno::CHILD.raw_os_error()))
                        }
                    },
                );
                let ie_pid = Pid::from_raw(
                    i32::try_from(ie_pid_raw.expect("saw child")).expect("pid fits i32"),
                )
                .expect("positive pid");
                let (_reaped, ie_status) = waitpid(Some(ie_pid), WaitOptions::empty())
                    .expect("reap ie child")
                    .expect("exited cleanly");
                let ie_int = matches!(
                    ie_res,
                    Err(super::super::ExecutionError::Checkout(
                        CheckoutError::Interrupted
                    ))
                );
                prop_assert!(ie_int);
                prop_assert_eq!(ie_status.exit_status(), Some(EXIT_OK));
                prop_assert!(!echild_marker.exists());

                // Interrupt latched during poll before Exited or TimedOut returns Interrupted.
                let exit_flag = AtomicBool::new(false);
                let mut fast = Command::new("/bin/sh");
                fast.args(["-c", "exit 0"]);
                let exit_res = super::super::run_with_timeout_with_poll(
                    &mut fast,
                    Duration::from_secs(5),
                    &exit_flag,
                    |_| {
                        exit_flag.store(true, Ordering::Release);
                        Ok(true)
                    },
                );
                let exit_int = matches!(
                    exit_res,
                    Err(super::super::ExecutionError::Checkout(
                        CheckoutError::Interrupted
                    ))
                );
                prop_assert!(exit_int);

                let to_flag = AtomicBool::new(false);
                let mut sleeper = Command::new("/bin/sh");
                sleeper.args(["-c", "sleep 30"]);
                let to_res = super::super::run_with_timeout_with_poll(
                    &mut sleeper,
                    Duration::ZERO,
                    &to_flag,
                    |_| {
                        to_flag.store(true, Ordering::Release);
                        Ok(false)
                    },
                );
                let to_int = matches!(
                    to_res,
                    Err(super::super::ExecutionError::Checkout(
                        CheckoutError::Interrupted
                    ))
                );
                prop_assert!(to_int);

                let parent_file = dir.path().join("int-parent.pid");
                let grand_file = dir.path().join("int-grand.pid");
                let int_flag = AtomicBool::new(false);
                let started = Instant::now();
                let int_res = thread::scope(|scope| {
                    let flipper = scope.spawn(|| {
                        let wait_start = Instant::now();
                        while (!parent_file.exists() || !grand_file.exists())
                            && wait_start.elapsed() < Duration::from_secs(4)
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                        int_flag.store(true, Ordering::Release);
                    });
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args([
                        "-c",
                        "printf '%s' \"$$\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; \
                         sleep 30 & g=$!; \
                         printf '%s' \"$g\" > \"$2.tmp\" && mv \"$2.tmp\" \"$2\"; \
                         wait",
                        "_",
                    ])
                    .arg(&parent_file)
                    .arg(&grand_file);
                    let res = super::super::run_with_timeout_with_poll(
                        &mut cmd,
                        Duration::from_secs(10),
                        &int_flag,
                        super::super::child_exited_without_reaping,
                    );
                    flipper.join().expect("flipper");
                    res
                });
                prop_assert!(started.elapsed() < Duration::from_secs(3));
                let got_int = matches!(
                    int_res,
                    Err(super::super::ExecutionError::Checkout(
                        CheckoutError::Interrupted
                    ))
                );
                prop_assert!(got_int);
                let parent_pid = Pid::from_raw(
                    fs::read_to_string(&parent_file)
                        .expect("parent pid")
                        .trim()
                        .parse::<i32>()
                        .expect("valid parent pid"),
                )
                .expect("positive parent pid");
                let grand_pid = Pid::from_raw(
                    fs::read_to_string(&grand_file)
                        .expect("grand pid")
                        .trim()
                        .parse::<i32>()
                        .expect("valid grand pid"),
                )
                .expect("positive grand pid");
                prop_assert_eq!(test_kill_process(parent_pid), Err(Errno::SRCH));
                prop_assert!(super::super::test_support::wait_for_terminated_descendant(
                    grand_pid
                ));

                let probe = Command::new(env::current_exe().expect("test binary"))
                    .args(["--exact", PROBE, "--ignored"])
                    .output()
                    .expect("run SIGTERM forwarding probe");
                prop_assert!(probe.status.success());
                prop_assert!(String::from_utf8_lossy(&probe.stdout).contains("1 passed"));
            }

            #[test]
            #[expect(
                clippy::expect_used,
                reason = "controlled build fixtures must succeed"
            )]
            fn run_build_forwards_interrupts(
                token in "[a-z0-9]{2,8}",
            ) {
                use super::super::{ExecutionError, run_build_with_interrupt};
                use crate::checkout::GitTreeId;
                use crate::Journal;

                let dir = tempfile::tempdir().expect("tempdir");
                let tree = GitTreeId::try_new("0".repeat(40)).expect("tree id");
                let journal = Journal::create(dir.path(), &tree).expect("journal");
                let build_marker = dir.path().join(format!("build-{token}"));
                let mut build_cmd = Command::new("/bin/sh");
                build_cmd
                    .args(["-c", ": > \"$1\"", "_"])
                    .arg(&build_marker);
                let build_res = run_build_with_interrupt(
                    &mut build_cmd,
                    &journal,
                    None,
                    &AtomicBool::new(true),
                );
                let build_int = matches!(
                    build_res,
                    Err(ExecutionError::Checkout(CheckoutError::Interrupted))
                );
                prop_assert!(build_int);
                prop_assert!(!build_marker.exists());

                let mut missing_cmd = Command::new(format!("/nonexistent-rti-build-{token}"));
                let spawn_err = run_build_with_interrupt(
                    &mut missing_cmd,
                    &journal,
                    None,
                    &AtomicBool::new(false),
                );
                prop_assert!(matches!(spawn_err, Err(ExecutionError::Io(_))));

                super::super::test_support::run_ignored_probe(
                    "execution::harness::test_support::assert_run_build_forwards_sigterm",
                );
            }

            #[test]
            #[expect(
                clippy::expect_used,
                reason = "controlled listing fixtures must succeed"
            )]
            fn listing_forwards_interrupts(
                token in "[a-z0-9]{2,8}",
            ) {
                use super::super::{Binary, ExecutionError, listing_with_interrupt};
                use crate::test_support::write_test_executable;
                use std::ffi::OsString;

                let dir = tempfile::tempdir().expect("tempdir");
                let list_marker = dir.path().join(format!("list-{token}"));
                let script = dir.path().join("fake-libtest");
                write_test_executable(
                    &script,
                    &format!(
                        "#!/bin/sh\n: > '{}'\necho 'boom-{token}' >&2\nexit 1\n",
                        list_marker.display()
                    ),
                )
                .expect("write fake libtest");
                let binary = Binary {
                    path: script,
                    package: dir.path().to_path_buf(),
                    library_path: OsString::new(),
                    cargo_env: Vec::new(),
                };
                let list_int = matches!(
                    listing_with_interrupt(&binary, &AtomicBool::new(true)),
                    Err(ExecutionError::Checkout(CheckoutError::Interrupted))
                );
                prop_assert!(list_int);
                prop_assert!(!list_marker.exists());

                let list_fail = listing_with_interrupt(&binary, &AtomicBool::new(false));
                let matched_fail = matches!(
                    &list_fail,
                    Err(ExecutionError::TestListingFailed { diagnostic })
                        if diagnostic.contains(&format!("boom-{token}"))
                );
                prop_assert!(matched_fail);
                prop_assert!(list_marker.exists());

                super::super::test_support::run_ignored_probe(
                    "execution::harness::test_support::assert_listing_forwards_sigterm",
                );
            }

            #[test]
            fn baseline_equivalent_forwards_sigterm(_dummy in Just(())) {
                super::super::test_support::run_ignored_probe(
                    "execution::harness::test_support::assert_baseline_equivalent_forwards_sigterm",
                );
            }

            #[test]
            fn check_equivalent_forwards_sigterm(_dummy in Just(())) {
                super::super::test_support::run_ignored_probe(
                    "execution::harness::test_support::assert_check_equivalent_forwards_sigterm",
                );
            }

            #[test]
            #[expect(
                clippy::expect_used,
                reason = "controlled suite lock fixtures must succeed"
            )]
            fn acquire_suite_lock_forwards_interrupts(subdir in "[a-z]{2,8}") {
                use super::super::{
                    ExecutionError, acquire_suite_lock, acquire_suite_lock_with_interrupt,
                };
                use std::fs::OpenOptions;

                let dir = tempfile::tempdir().expect("tempdir");
                let lock_dir = dir.path().join(&subdir);
                fs::create_dir_all(&lock_dir).expect("create lock dir");
                let held = OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(lock_dir.join("suite-exec.lock"))
                    .expect("open lock");
                held.lock().expect("hold lock");
                let lock_flag = AtomicBool::new(false);
                let lock_res = thread::scope(|scope| {
                    let flipper = scope.spawn(|| {
                        thread::sleep(Duration::from_millis(25));
                        lock_flag.store(true, Ordering::Release);
                    });
                    let res = acquire_suite_lock_with_interrupt(&lock_dir, &lock_flag);
                    flipper.join().expect("flipper");
                    res
                });
                let lock_int = matches!(
                    lock_res,
                    Err(ExecutionError::Checkout(CheckoutError::Interrupted))
                );
                prop_assert!(lock_int);
                drop(held);
                let acquired =
                    acquire_suite_lock_with_interrupt(&lock_dir, &AtomicBool::new(false));
                prop_assert!(acquired.is_ok());
                drop(acquired);
                let direct_lock = acquire_suite_lock(&lock_dir);
                prop_assert!(direct_lock.is_ok());
                super::super::test_support::run_ignored_probe(
                    "execution::harness::test_support::assert_acquire_suite_lock_forwards_sigterm",
                );
            }
        }
    }

    mod output_checked {
        //! Property checks for interruptible process-group subprocess execution.
        use super::super::{SubprocessError, output_checked, output_checked_with_poll};
        use core::sync::atomic::{AtomicBool, Ordering};
        use core::time::Duration;
        use proptest::prelude::*;
        use rustix::io::Errno;
        use rustix::process::{Pid, WaitOptions, test_kill_process, waitpid};
        use std::fs;
        use std::io::{self, pipe};
        use std::process::{Command, Stdio};
        use std::sync::mpsc;
        use std::thread;
        use std::time::Instant;

        proptest! {
            #![proptest_config(super::super::super::test_support::cases(3))]

            #[test]
            #[expect(
                clippy::expect_used,
                reason = "controlled shell fixtures must spawn cleanly"
            )]
            fn forwards_interrupts_and_reaps_descendants_across_tokens(
                token in "[a-z0-9]{2,8}",
            ) {
                const EXIT_OK: i32 = 0;

                let dir = tempfile::tempdir().expect("tempdir");
                let pre_marker = dir.path().join(format!("pre-{token}"));
                let mut pre_cmd = Command::new("/bin/sh");
                pre_cmd.args(["-c", ": > \"$1\"", "_"]).arg(&pre_marker);
                let pre_int = matches!(
                    output_checked(&mut pre_cmd, &AtomicBool::new(true)),
                    Err(SubprocessError::Interrupted)
                );
                prop_assert!(pre_int);
                prop_assert!(!pre_marker.exists());

                let pid_file = dir.path().join("sleep.pid");
                let mid_flag = AtomicBool::new(false);
                let started = Instant::now();
                let mid_res = thread::scope(|scope| {
                    let flipper = scope.spawn(|| {
                        let wait = Instant::now();
                        while !pid_file.exists() && wait.elapsed() < Duration::from_secs(4) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        mid_flag.store(true, Ordering::Release);
                    });
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args([
                        "-c",
                        "printf '%s' \"$$\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; sleep 30",
                        "_",
                    ])
                    .arg(&pid_file);
                    let res = output_checked(&mut cmd, &mid_flag);
                    flipper.join().expect("flipper");
                    res
                });
                prop_assert!(started.elapsed() < Duration::from_secs(3));
                let mid_int = matches!(mid_res, Err(SubprocessError::Interrupted));
                prop_assert!(mid_int);
                let sleep_pid = Pid::from_raw(
                    fs::read_to_string(&pid_file)
                        .expect("sleep pid")
                        .trim()
                        .parse::<i32>()
                        .expect("valid pid"),
                )
                .expect("positive pid");
                prop_assert_eq!(test_kill_process(sleep_pid), Err(Errno::SRCH));

                let (null_read, null_write) = pipe().expect("pipe");
                let (done_tx, done_rx) = mpsc::channel();
                let watchdog_timed_out = AtomicBool::new(false);
                let watchdog_flag = &watchdog_timed_out;
                let cat_out = thread::scope(|scope| {
                    let watchdog = scope.spawn(move || {
                        let _writer = null_write;
                        if done_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                            watchdog_flag.store(true, Ordering::Release);
                        }
                    });
                    let mut cat_cmd = Command::new("/bin/cat");
                    cat_cmd.stdin(Stdio::from(null_read));
                    let res = output_checked(&mut cat_cmd, &AtomicBool::new(false));
                    let _sent = done_tx.send(());
                    watchdog.join().expect("eof watchdog");
                    res
                })
                .expect("output_checked delivers immediate EOF via Stdio::null()");
                prop_assert!(!watchdog_timed_out.load(Ordering::Acquire));
                prop_assert!(cat_out.status.success());
                prop_assert!(cat_out.stdout.is_empty());

                let (read_end, write_end) = pipe().expect("pipe");
                let grand_file = dir.path().join("desc.pid");
                let grand_ready = dir.path().join("desc.ready");
                let mut desc_cmd = Command::new("/bin/sh");
                desc_cmd
                    .args([
                        "-c",
                        "exec 3<&0; ( : > \"$2\"; exec cat <&3 ) & g=$!; \
                         printf '%s' \"$g\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; \
                         while [ ! -f \"$2\" ]; do :; done; printf '%s' \"$3\"",
                        "_",
                    ])
                    .arg(&grand_file)
                    .arg(&grand_ready)
                    .arg(&token);
                let out = super::super::output_checked_with_stdin(
                    &mut desc_cmd,
                    Stdio::from(read_end),
                    &AtomicBool::new(false),
                    super::super::child_exited_without_reaping,
                )
                .expect("exiting child with descendant holding stdout completes");
                prop_assert!(out.status.success());
                prop_assert_eq!(out.stdout, token.as_bytes());
                let grand_pid = Pid::from_raw(
                    fs::read_to_string(&grand_file)
                        .expect("grand pid")
                        .trim()
                        .parse::<i32>()
                        .expect("valid grand pid"),
                )
                .expect("positive grand pid");
                prop_assert!(grand_ready.exists());
                prop_assert!(super::super::test_support::wait_for_terminated_descendant(
                    grand_pid
                ));
                drop(write_end);

                let unlatched = AtomicBool::new(false);
                let mut poll_cmd = Command::new("/bin/sh");
                poll_cmd.args(["-c", "sleep 30"]);
                let mut poll_pid_raw = None;
                let poll_err = output_checked_with_poll(&mut poll_cmd, &unlatched, |child| {
                    poll_pid_raw = Some(child.id());
                    Err(io::Error::other("poll"))
                });
                let poll_io = matches!(poll_err, Err(SubprocessError::Io(_)));
                prop_assert!(poll_io);
                let poll_pid = Pid::from_raw(
                    i32::try_from(poll_pid_raw.expect("saw child")).expect("pid fits i32"),
                )
                .expect("positive pid");
                prop_assert_eq!(test_kill_process(poll_pid), Err(Errno::SRCH));

                let echild_ready = dir.path().join("echild-ready");
                let echild_marker = dir.path().join("echild-term");
                let mut echild_cmd = Command::new("/bin/sh");
                echild_cmd
                    .args([
                        "-c",
                        "trap 'printf term > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.1",
                        "_",
                    ])
                    .arg(&echild_ready)
                    .arg(&echild_marker);
                let mut echild_pid_raw = None;
                let echild_res = output_checked_with_poll(&mut echild_cmd, &unlatched, |child| {
                    let wait = Instant::now();
                    while !echild_ready.exists() && wait.elapsed() < Duration::from_secs(4) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    echild_pid_raw = Some(child.id());
                    Err(io::Error::from_raw_os_error(Errno::CHILD.raw_os_error()))
                });
                let unowned_pid = Pid::from_raw(
                    i32::try_from(echild_pid_raw.expect("saw echild")).expect("pid fits i32"),
                )
                .expect("positive pid");
                let (_reaped, status) = waitpid(Some(unowned_pid), WaitOptions::empty())
                    .expect("reap echild")
                    .expect("exited cleanly");
                let is_echild = matches!(
                    &echild_res,
                    Err(SubprocessError::Io(io_err))
                        if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                );
                prop_assert!(is_echild);
                prop_assert_eq!(status.exit_status(), Some(EXIT_OK));
                prop_assert!(!echild_marker.exists());
            }
        }
    }

    mod has_result {
        //! Libtest result matching holds across arbitrary valid test paths.
        use super::super::{LibtestStatus, has_result};

        proptest::proptest! {
            #![proptest_config(super::super::super::test_support::cases(16))]
            #[test]
            fn matches_closed_statuses_for_arbitrary_test_names(name in "[a-z][a-z0-9_]{0,8}::[a-z][a-z0-9_]{0,8}") {
                let ok_footer = format!("running 1 test\ntest {name} ... ok\n\nsuccesses:\n    {name}\n");
                proptest::prop_assert!(has_result(&ok_footer, &name, LibtestStatus::Ok));
                proptest::prop_assert!(!has_result(&ok_footer, &name, LibtestStatus::Failed));

                let fail_footer = format!("running 1 test\ntest {name} ... FAILED\n\nfailures:\n    {name}\n");
                proptest::prop_assert!(has_result(&fail_footer, &name, LibtestStatus::Failed));
                proptest::prop_assert!(!has_result(&fail_footer, &name, LibtestStatus::Ok));
            }
        }
    }

    mod package_id {
        //! Package identity resolution preserves arbitrary valid package names.
        proptest::proptest! {
            #![proptest_config(super::super::super::test_support::cases(3))]
            #[test] fn forwards_selected_package_identity(package in "[a-z][a-z0-9_-]{0,8}"){super::super::test_support::package_id_contract(&package);}
        }
    }

    mod parse_optional_package_id {
        //! Optional Cargo artifact `package_id` parsing rejects non-strings and preserves valid IDs.
        use super::super::{
            ArtifactPackageIdError, PackageId, PackageIdError, parse_optional_package_id,
        };
        use proptest::collection::vec;
        use proptest::prelude::*;
        use serde_json::{Number, Value, json};

        fn non_string_json_value() -> impl Strategy<Value = Value> {
            prop_oneof![
                any::<bool>().prop_map(Value::Bool),
                any::<i64>().prop_map(|num| Value::Number(Number::from(num))),
                any::<u64>().prop_map(|num| Value::Number(Number::from(num))),
                (any::<i16>(), any::<u16>()).prop_filter_map("finite float", |(whole, frac)| {
                    serde_json::from_str::<Value>(&format!("{whole}.{frac}")).ok()
                }),
                vec(any::<bool>(), 0..4)
                    .prop_map(|items| Value::Array(items.into_iter().map(Value::Bool).collect())),
                ("[a-z]{1,6}", any::<i64>()).prop_map(|(key, val)| json!({ key: val })),
            ]
        }

        proptest::proptest! {
            #![proptest_config(super::super::super::test_support::cases(32))]
            #[test]
            fn rejects_every_non_string_json_kind(value in non_string_json_value()) {
                let record = json!({ "package_id": value });
                prop_assert_eq!(
                    parse_optional_package_id(&record),
                    Err(ArtifactPackageIdError::NonString)
                );
            }

            #[test]
            fn preserves_arbitrary_non_empty_strings(raw in ".{1,64}") {
                let record = json!({ "package_id": raw });
                let parsed = parse_optional_package_id(&record)
                    .map(|opt| opt.map(PackageId::into_inner));
                prop_assert_eq!(parsed, Ok(Some(raw)));
            }

            #[test]
            fn accepts_absent_or_null_and_rejects_empty(other_key in "[a-z]{1,8}") {
                prop_assume!(other_key != "package_id");
                prop_assert_eq!(parse_optional_package_id(&json!({ other_key: "x" })), Ok(None));
                prop_assert_eq!(parse_optional_package_id(&json!({ "package_id": Value::Null })), Ok(None));
                prop_assert_eq!(
                    parse_optional_package_id(&json!({ "package_id": "" })),
                    Err(ArtifactPackageIdError::Invalid(PackageIdError::Empty))
                );
            }
        }
    }

    mod result_body {
        //! Libtest summary splitting preserves arbitrary preceding bodies and rejects mismatches.
        use super::super::result_body;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(super::super::super::test_support::cases(32))]
            #[test]
            fn returns_exact_body_only_when_final_line_starts_with_prefix(
                body in "[a-z0-9 :._\n]{0,40}",
                prefix in "[a-z]{1,8}:",
                junk in "[a-z]{1,6} ",
                rest in "[a-z0-9 .]{0,16}",
                trailing in "[ \n]{0,4}",
            ) {
                let valid = format!("{body}\n{prefix}{rest}{trailing}");
                prop_assert_eq!(result_body(&valid, &prefix), Some(body.as_str()));

                let junk_prefixed = format!("{body}\n{junk}{prefix}{rest}{trailing}");
                prop_assert_eq!(result_body(&junk_prefixed, &prefix), None);

                let wrong = format!("not_{prefix}");
                prop_assert_eq!(result_body(&valid, &wrong), None);

                let single_line = format!("{prefix}{rest}");
                prop_assert_eq!(result_body(&single_line, &prefix), None);
            }
        }
    }
}
