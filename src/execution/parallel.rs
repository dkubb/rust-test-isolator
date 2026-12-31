//! Bounded parallel mutation scheduling and isolated worker execution.

#[cfg(test)]
mod test_support;

use super::{Campaign, ExecutionError, REPORT_VERSION, diagnostic};
#[cfg(test)]
use super::{OracleRequest, oracle_with};
use crate::checkout::{GitTreeId, LIFECYCLE_SOCKET, LifecyclePhase, arm_interrupts};
use crate::discovery::{DiscoveryError, RunnerAction, runner, write_worker_config};
use crate::mutation::{Challenge, MutantId};
use crate::workspace::{PackageName, SourcePath};
use crate::{Journal, SourceSubstitution};
use core::hash::Hasher as _;
use core::iter::repeat_with;
use core::num::NonZeroUsize;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use rustix::io::{Errno, retry_on_intr};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read as _, Seek as _, Write};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

/// Filename inside the campaign output directory holding the parallel worker plan.
pub(super) const PLAN_FILE: &str = "parallel.json";
/// Exit code returned when every mutant in the merged report is proof-killed.
const EXIT_PASS: u8 = 0;
/// Exit code returned when at least one mutant in the merged report is not proof-killed.
const EXIT_FINDINGS: u8 = 1;
/// Maximum bytes read from a single worker lifecycle callback message.
const MESSAGE_LIMIT: u64 = 0x0001_0000;
/// Timeout waiting for one worker lifecycle socket message.
const MESSAGE_TIMEOUT_SECS: u64 = 30;
/// Grace period after `SIGTERM` before `SIGKILL`ing a cancelled worker process group.
///
/// Strictly exceeds `cargo-verus-mutants`'s 10s oracle grace and stays strictly below the outer
/// checkout supervisor's 16s grace so scratch cleanup completes before outer `SIGKILL`.
const STOP_GRACE_SECS: u64 = 11;
/// Default shared baseline timeout matching `cargo-verus-mutants`'s `timeout_seconds` default.
const DEFAULT_BASELINE_TIMEOUT_SECS: u64 = 240;
/// Top-level Cargo target subdirectories excluded when seeding worker targets.
const SKIP_TARGET_TOP: &[&str] = &[
    "rti",
    "verus-mutants",
    "rti-checkouts",
    ".cargo-lock",
    ".cargo-build-lock",
    ".cargo-artifact-lock",
];
/// Cargo profile-level subdirectories excluded when seeding worker targets (depth 2 and depth 3).
const SKIP_TARGET_PROFILE: &[&str] = &[
    "incremental",
    "examples",
    ".cargo-lock",
    ".cargo-build-lock",
    ".cargo-artifact-lock",
];

vstd::prelude::verus! {
    /// Compute `(workers, per_worker_verus_threads)` for a parallel campaign when both `jobs >= 2`
    /// and `selected_count >= 2`, guaranteeing `2 <= workers <= jobs`, `workers <= selected_count`,
    /// `threads >= 1`, and `workers * threads <= jobs`.
    #[expect(
        clippy::arithmetic_side_effects,
        clippy::integer_division,
        clippy::integer_division_remainder_used,
        reason = "Verus proves workers >= 2, threads >= 1, and workers * threads <= jobs"
    )]
    const fn parallel_budget(jobs: usize, selected_count: usize) -> (budget: Option<(usize, usize)>)
        ensures
            match budget {
                None => {
                    vstd::prelude::SpecOrd::spec_le(jobs, 1_usize)
                        || vstd::prelude::SpecOrd::spec_le(selected_count, 1_usize)
                }
                Some((workers, threads)) => {
                    vstd::prelude::SpecOrd::spec_ge(workers, 2_usize)
                        && vstd::prelude::SpecOrd::spec_le(workers, jobs)
                        && vstd::prelude::SpecOrd::spec_le(workers, selected_count)
                        && vstd::prelude::SpecOrd::spec_ge(threads, 1_usize)
                        && vstd::prelude::SpecOrd::spec_le(
                            vstd::prelude::SpecMul::spec_mul(workers, threads),
                            jobs,
                        )
                }
            },
    {
        if jobs <= 1 || selected_count <= 1 {
            return None;
        }
        let workers = if jobs < selected_count {
            jobs
        } else {
            selected_count
        };
        let threads = jobs / workers;
        assert(vstd::prelude::SpecOrd::spec_ge(workers, 2_usize));
        assert(vstd::prelude::SpecOrd::spec_le(workers, jobs));
        assert(vstd::prelude::SpecOrd::spec_ge(threads, 1_usize)) by (nonlinear_arith)
            requires
                vstd::prelude::SpecOrd::spec_ge(workers, 2_usize),
                vstd::prelude::SpecOrd::spec_le(workers, jobs),
                threads == vstd::prelude::SpecEuclideanOrRealDiv::spec_euclidean_or_real_div(
                    jobs,
                    workers,
                ),
        ;
        assert(vstd::prelude::SpecOrd::spec_le(
            vstd::prelude::SpecMul::spec_mul(workers, threads),
            jobs,
        )) by (nonlinear_arith)
            requires
                vstd::prelude::SpecOrd::spec_ge(workers, 2_usize),
                vstd::prelude::SpecOrd::spec_le(workers, jobs),
                threads == vstd::prelude::SpecEuclideanOrRealDiv::spec_euclidean_or_real_div(
                    jobs,
                    workers,
                ),
        ;
        Some((workers, threads))
    }
}

/// Validated concurrency budget for a parallel mutation campaign.
///
/// Guarantees `workers >= 2`, `workers <= jobs`, `verus_threads >= 1`, and
/// `workers * verus_threads <= jobs` by construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParallelBudget {
    /// Total `--jobs` budget capping combined worker and solver concurrency.
    jobs: NonZeroUsize,
    /// Per-worker Verus solver thread cap (`workers * verus_threads <= jobs`).
    verus_threads: NonZeroUsize,
    /// Number of concurrent isolated worker sandboxes (`>= 2`).
    workers: NonZeroUsize,
}

impl ParallelBudget {
    /// Construct a validated budget when `workers >= 2`, `workers <= selected_count`, and
    /// `workers * verus_threads <= jobs`.
    #[inline]
    #[must_use]
    pub const fn try_new(
        jobs: NonZeroUsize,
        selected_count: usize,
        workers: NonZeroUsize,
        verus_threads: NonZeroUsize,
    ) -> Option<Self> {
        let Some(total) = workers.get().checked_mul(verus_threads.get()) else {
            return None;
        };
        if workers.get() < 2 || workers.get() > selected_count || total > jobs.get() {
            return None;
        }
        Some(Self {
            jobs,
            verus_threads,
            workers,
        })
    }

    /// Return the total `--jobs` concurrency budget.
    #[inline]
    #[must_use]
    pub const fn jobs(self) -> NonZeroUsize {
        self.jobs
    }

    /// Return the per-worker Verus solver thread cap (`workers * verus_threads <= jobs`).
    #[inline]
    #[must_use]
    pub const fn verus_threads(self) -> NonZeroUsize {
        self.verus_threads
    }

    /// Return the number of concurrent isolated worker sandboxes (`>= 2`).
    #[inline]
    #[must_use]
    pub const fn workers(self) -> NonZeroUsize {
        self.workers
    }
}

/// Execution schedule chosen for a mutation campaign.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Schedule {
    /// Execute mutations across isolated scratch clones and per-worker target directories.
    Parallel(ParallelBudget),
    /// Execute mutations serially in place inside the live checkout with zero clone overhead.
    Serial {
        /// Optional Verus solver thread bound forwarded to `RTI_VERUS_THREADS`.
        verus_threads: Option<NonZeroUsize>,
    },
}

impl Schedule {
    /// Select a serial or bounded parallel mutation schedule from `--jobs` and the selected mutant count.
    #[inline]
    #[must_use]
    pub fn from_jobs(jobs: Option<NonZeroUsize>, selected_count: usize) -> Self {
        let Some(limit) = jobs else {
            return Self::Serial {
                verus_threads: None,
            };
        };
        parallel_budget(limit.get(), selected_count)
            .and_then(|(workers, threads)| {
                let workers_nz = NonZeroUsize::new(workers)?;
                let threads_nz = NonZeroUsize::new(threads)?;
                ParallelBudget::try_new(limit, selected_count, workers_nz, threads_nz)
            })
            .map_or(
                Self::Serial {
                    verus_threads: Some(limit),
                },
                Self::Parallel,
            )
    }
}

/// Serialized representation of [`ParallelPlan`] stored in `parallel.json`.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawParallelPlan {
    /// Total `--jobs` budget used for baseline verification and worker thread bounding.
    jobs: NonZeroUsize,
    /// Effective Cargo target directory warmed by baseline and seeded into workers.
    target: PathBuf,
    /// Per-worker Verus solver thread cap (`workers * verus_threads <= jobs`).
    verus_threads: NonZeroUsize,
    /// Number of concurrent isolated worker sandboxes (`>= 2`).
    workers: NonZeroUsize,
}

/// Validated parallel worker plan decoded from or written to `parallel.json`.
#[derive(Debug)]
pub(super) struct ParallelPlan {
    /// Constructively validated concurrency budget.
    budget: ParallelBudget,
    /// Effective Cargo target directory warmed by baseline and seeded into workers.
    target: PathBuf,
}

impl ParallelPlan {
    /// Construct and validate a parallel plan against `selected_count`.
    fn new(
        jobs: NonZeroUsize,
        selected_count: usize,
        target: PathBuf,
        workers: NonZeroUsize,
        verus_threads: NonZeroUsize,
    ) -> Result<Self, ExecutionError> {
        let budget = ParallelBudget::try_new(jobs, selected_count, workers, verus_threads)
            .ok_or(ExecutionError::InvalidParallelPlan)?;
        Ok(Self { budget, target })
    }

    /// Validate against `selected_count` and persist `parallel.json` into `directory`.
    pub(super) fn write(
        directory: &Path,
        budget: ParallelBudget,
        selected_count: usize,
        target: PathBuf,
    ) -> Result<(), ExecutionError> {
        let plan = Self::new(
            budget.jobs(),
            selected_count,
            target,
            budget.workers(),
            budget.verus_threads(),
        )?;
        let raw = RawParallelPlan {
            jobs: plan.budget.jobs(),
            target: plan.target,
            verus_threads: plan.budget.verus_threads(),
            workers: plan.budget.workers(),
        };
        fs::write(directory.join(PLAN_FILE), serde_json::to_vec(&raw)?)?;
        Ok(())
    }

    /// Decode and validate `parallel.json` from `directory`.
    fn load(directory: &Path, selected_count: usize) -> Result<Self, ExecutionError> {
        let raw: RawParallelPlan = serde_json::from_slice(&fs::read(directory.join(PLAN_FILE))?)?;
        Self::new(
            raw.jobs,
            selected_count,
            raw.target,
            raw.workers,
            raw.verus_threads,
        )
    }
}

/// Reason a multi-job mutation campaign fell back from isolated clones to serial execution.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) enum ParallelFallbackReason {
    /// An ancestor directory above the workspace root defines `.cargo/config.toml` or `.cargo/config`.
    #[verin(wire = "ancestor_cargo_config")]
    AncestorCargoConfig,
    /// `.rti-equivalents.toml` or `target/` references Dylint libraries incompatible with cloning.
    #[verin(wire = "dylint_under_target")]
    DylintUnderTarget,
    /// Cargo metadata declares a local path dependency or member outside the workspace root.
    #[verin(wire = "external_path_dependency")]
    ExternalPathDependency,
    /// `Cargo.toml` exists, but `cargo metadata --locked` failed or emitted invalid JSON.
    #[verin(wire = "metadata_unavailable")]
    MetadataUnavailable,
    /// SHA-256 Git repository with `.rti-equivalents.toml` needs live `.git` object-format context.
    #[verin(wire = "sha256_equivalence_policy")]
    Sha256EquivalencePolicy,
    /// Workspace contains an absolute or escaping symlink that would reference live files from a clone.
    #[verin(wire = "workspace_symlink")]
    WorkspaceSymlink,
}

/// Lexically normalize `.` and `..` components on an absolute path without requiring disk existence.
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let _popped = normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

/// Resolve `$CARGO_HOME` (or `$HOME/.cargo`) canonically so global user Cargo config is ignored.
fn resolve_cargo_home() -> Option<PathBuf> {
    let raw = env::var_os("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))?;
    Some(raw.canonicalize().unwrap_or(raw))
}

/// Return whether any ancestor directory strictly above `canon_root` (excluding `$CARGO_HOME`)
/// contains `.cargo/config.toml` or `.cargo/config`.
fn has_ancestor_cargo_config(canon_root: &Path, cargo_home: Option<&Path>) -> bool {
    for ancestor in canon_root.ancestors().skip(1) {
        let cargo_dir = ancestor.join(".cargo");
        if cargo_home.is_some_and(|home| {
            cargo_dir
                .canonicalize()
                .ok()
                .as_deref()
                .is_some_and(|resolved| resolved == home)
        }) {
            continue;
        }
        if cargo_dir.join("config.toml").is_file() || cargo_dir.join("config").is_file() {
            return true;
        }
    }
    false
}

/// Return whether `resolved` lies inside any `<member_dir>/target/` directory omitted by `copy_workspace`.
fn is_inside_member_target(resolved: &Path, canon_root: &Path) -> bool {
    if !resolved.starts_with(canon_root) {
        return false;
    }
    for ancestor in resolved.ancestors() {
        if !ancestor.starts_with(canon_root) {
            break;
        }
        if ancestor.file_name().is_some_and(|name| name == "target")
            && ancestor
                .parent()
                .is_some_and(|parent| parent.join("Cargo.toml").is_file())
        {
            return true;
        }
    }
    false
}

/// Canonicalize the deepest existing ancestor of `path`, preserving remaining lexical tail segments.
fn canonicalize_prefix(path: &Path) -> PathBuf {
    let lexical = normalize_lexical(path);
    if let Ok(resolved) = lexical.canonicalize() {
        return resolved;
    }
    let mut tail = Vec::new();
    let mut cursor = lexical.as_path();
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if let Ok(mut base) = parent.canonicalize() {
            for part in tail.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        cursor = parent;
    }
    lexical
}

/// Return whether `.rti-equivalents.toml` or `target/` configures Dylint artifacts under `target/`,
/// under a member's `target/`, or via a relative path escaping `canon_root`.
fn has_dylint_under_target(canon_root: &Path, target: &Path) -> Result<bool, ExecutionError> {
    let default_target = canon_root.join("target");
    if target.join("dylint").is_dir() || default_target.join("dylint").is_dir() {
        return Ok(true);
    }
    let policy_path = canon_root.join(".rti-equivalents.toml");
    if !policy_path.is_file() {
        return Ok(false);
    }
    let parsed: toml::Table = fs::read_to_string(policy_path)?
        .parse()
        .map_err(|source| ExecutionError::Discovery(DiscoveryError::TomlDeserialize(source)))?;
    let canon_target = canonicalize_prefix(target);
    let Some(entries) = parsed.get("equivalent").and_then(toml::Value::as_array) else {
        return Ok(false);
    };
    for entry in entries {
        let Some(lib_raw) = entry.get("dylint_library").and_then(toml::Value::as_str) else {
            continue;
        };
        let lib_path = Path::new(lib_raw);
        let joined = if lib_path.is_absolute() {
            lib_path.to_path_buf()
        } else {
            canon_root.join(lib_path)
        };
        let lexical = normalize_lexical(&joined);
        let resolved = canonicalize_prefix(&joined);
        let hits_excluded = |path: &Path| {
            path.starts_with(&canon_target)
                || path.starts_with(&default_target)
                || is_inside_member_target(path, canon_root)
                || (!lib_path.is_absolute() && !path.starts_with(canon_root))
        };
        if hits_excluded(&lexical) || hits_excluded(&resolved) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Return whether any symlink in the cloned workspace tree is absolute or resolves outside `canon_root`.
fn has_unsafe_workspace_symlink(canon_root: &Path) -> Result<bool, ExecutionError> {
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = canon_root.join(&rel);
        let is_cargo_dir = dir.join("Cargo.toml").is_file();
        for dir_entry in fs::read_dir(&dir)? {
            let entry = dir_entry?;
            let name = entry.file_name();
            let kind = entry.file_type()?;
            if name == ".git"
                || name == ".verus-mutants"
                || (kind.is_dir()
                    && name == "target"
                    && (rel.as_os_str().is_empty() || is_cargo_dir))
            {
                continue;
            }
            let child_path = entry.path();
            if kind.is_symlink() {
                let raw_target = fs::read_link(&child_path)?;
                if raw_target.is_absolute() {
                    return Ok(true);
                }
                let lexical = normalize_lexical(&dir.join(&raw_target));
                if !lexical.starts_with(canon_root) {
                    return Ok(true);
                }
                if child_path
                    .canonicalize()
                    .is_ok_and(|resolved| !resolved.starts_with(canon_root))
                {
                    return Ok(true);
                }
            } else if kind.is_dir() {
                stack.push(rel.join(&name));
            } else {
                // Regular files and special entries cannot redirect reads outside the clone.
            }
        }
    }
    Ok(false)
}

/// Inspect the workspace and policy environment for conditions that require serial in-place fallback.
pub(super) fn compatibility_fallback(
    source_root: &Path,
    tree: &GitTreeId,
    target: &Path,
    cargo: &Path,
) -> Result<Option<ParallelFallbackReason>, ExecutionError> {
    const SHA256_HEX_LEN: usize = 64;
    let canon_root = source_root.canonicalize()?;
    let cargo_home = resolve_cargo_home();
    if has_ancestor_cargo_config(&canon_root, cargo_home.as_deref()) {
        return Ok(Some(ParallelFallbackReason::AncestorCargoConfig));
    }
    match collect_local_packages(&canon_root, cargo) {
        LocalPackages::NoManifest => {}
        LocalPackages::Failed => {
            return Ok(Some(ParallelFallbackReason::MetadataUnavailable));
        }
        LocalPackages::Loaded {
            external_paths: true,
            stems: _stems,
        } => {
            return Ok(Some(ParallelFallbackReason::ExternalPathDependency));
        }
        LocalPackages::Loaded {
            external_paths: false,
            stems: _stems,
        } => {}
    }
    if has_dylint_under_target(&canon_root, target)? {
        return Ok(Some(ParallelFallbackReason::DylintUnderTarget));
    }
    if has_unsafe_workspace_symlink(&canon_root)? {
        return Ok(Some(ParallelFallbackReason::WorkspaceSymlink));
    }
    if tree.as_inner().len() == SHA256_HEX_LEN && canon_root.join(".rti-equivalents.toml").is_file()
    {
        return Ok(Some(ParallelFallbackReason::Sha256EquivalencePolicy));
    }
    Ok(None)
}

/// Send a Unix signal to a worker process group, ignoring already-exited groups.
fn signal_group(pgid: u32, sig: Signal) {
    if let Ok(raw) = i32::try_from(pgid)
        && let Some(pid) = Pid::from_raw(raw)
    {
        let _ignored = retry_on_intr(|| kill_process_group(pid, sig));
    }
}

/// Return whether `err` represents `ECHILD`, meaning this process no longer owns the child PID.
fn is_echild_error(err: &ExecutionError) -> bool {
    matches!(
        err,
        ExecutionError::Io(io_err)
            if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
    )
}

/// Report whether `child` has exited without reaping it so its process group can be signaled safely.
fn child_exited_without_reaping(child: &Child) -> Result<bool, ExecutionError> {
    let options = WaitIdOptions::EXITED
        .union(WaitIdOptions::NOHANG)
        .union(WaitIdOptions::NOWAIT);
    let info = retry_on_intr(|| waitid(WaitId::Pid(Pid::from_child(child)), options))
        .map_err(io::Error::from)?;
    Ok(info.is_some())
}

/// Stop and reap a worker process group using an injectable exit-poll predicate.
///
/// Non-`ECHILD` poll errors still send `SIGTERM` and preserve the grace window so an owned
/// worker leader can forward cancellation to independently grouped descendants, and ownership
/// is re-checked once more at grace expiration before escalating to `SIGKILL`.
fn stop_and_reap_with_poll(
    child: &mut Child,
    grace: Duration,
    mut poll: impl FnMut(&Child) -> Result<bool, ExecutionError>,
) -> Result<ExitStatus, ExecutionError> {
    let pgid = child.id();
    match poll(child) {
        Ok(true) => {
            signal_group(pgid, Signal::KILL);
            return Ok(child.wait()?);
        }
        Err(err) if is_echild_error(&err) => return Err(err),
        Ok(false) | Err(_) => {}
    }
    signal_group(pgid, Signal::TERM);
    let started = Instant::now();
    while grace.checked_sub(started.elapsed()).is_some() {
        match poll(child) {
            Ok(true) => break,
            Err(err) if is_echild_error(&err) => return Err(err),
            Ok(false) | Err(_) => {}
        }
        thread::sleep(Duration::from_millis(25));
    }
    if let Err(err) = poll(child)
        && is_echild_error(&err)
    {
        return Err(err);
    }
    signal_group(pgid, Signal::KILL);
    Ok(child.wait()?)
}

/// Stop and reap a worker process group without reaping the leader PID before signaling its group.
fn stop_and_reap(child: &mut Child, grace: Duration) -> Result<ExitStatus, ExecutionError> {
    stop_and_reap_with_poll(child, grace, child_exited_without_reaping)
}

/// RAII guard guaranteeing a spawned process-group child is killed and reaped on every exit path.
struct WorkerChildGuard {
    /// Active child process, cleared once reaped or disarmed on `ECHILD`.
    child: Option<Child>,
    /// Graceful `SIGTERM` window before escalating to `SIGKILL`.
    grace: Duration,
}

impl WorkerChildGuard {
    /// Take ownership of a freshly spawned process-group child.
    const fn new(child: Child, grace: Duration) -> Self {
        Self {
            child: Some(child),
            grace,
        }
    }

    /// Check whether the guarded child exited without reaping it, disarming on `ECHILD`.
    fn exited_without_reaping_with_poll(
        &mut self,
        mut poll: impl FnMut(&Child) -> Result<bool, ExecutionError>,
    ) -> Result<bool, ExecutionError> {
        let Some(child) = self.child.as_ref() else {
            return Ok(true);
        };
        match poll(child) {
            Err(err) if is_echild_error(&err) => {
                let _disarmed = self.child.take();
                Err(err)
            }
            other => other,
        }
    }

    /// Check whether the guarded child exited without reaping it, disarming on `ECHILD`.
    fn exited_without_reaping(&mut self) -> Result<bool, ExecutionError> {
        self.exited_without_reaping_with_poll(child_exited_without_reaping)
    }

    /// Kill any surviving process-group members and reap an already-exited child.
    fn finish_exited(&mut self) -> Result<ExitStatus, ExecutionError> {
        let mut child = self.child.take().ok_or(ExecutionError::CargoInterrupted)?;
        signal_group(child.id(), Signal::KILL);
        Ok(child.wait()?)
    }

    /// Stop the process group with `SIGTERM`, escalate to `SIGKILL`, and reap the child.
    fn stop_and_reap(&mut self) -> Result<ExitStatus, ExecutionError> {
        let Some(mut child) = self.child.take() else {
            return Err(ExecutionError::CargoInterrupted);
        };
        stop_and_reap(&mut child, self.grace)
    }
}

impl Drop for WorkerChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _reaped = stop_and_reap(&mut child, self.grace);
        }
    }
}

/// RAII guard latching `local_cancel` whenever a worker thread exits without disarming (including panics).
struct CancelOnDrop<'flag> {
    /// Shared run-local cancellation flag.
    flag: &'flag AtomicBool,
    /// Cleared only when the guarded worker completes with `Ok`.
    armed: bool,
}

impl<'flag> CancelOnDrop<'flag> {
    /// Create an armed cancellation guard for one worker thread.
    const fn new(flag: &'flag AtomicBool) -> Self {
        Self { flag, armed: true }
    }

    /// Disarm the guard after successful completion.
    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(true, Ordering::Release);
        }
    }
}

/// Partition `selected` into `workers` balanced, deterministic, non-empty shards via round-robin.
fn partition_shards(selected: &[Challenge], workers: NonZeroUsize) -> Vec<Vec<Challenge>> {
    let count = workers.get();
    let mut shards: Vec<Vec<Challenge>> = repeat_with(Vec::new).take(count).collect();
    for (index, item) in selected.iter().enumerate() {
        let slot = index.rem_euclid(count);
        if let Some(bucket) = shards.get_mut(slot) {
            bucket.push(item.clone());
        }
    }
    shards
}

/// Check whether either the process-wide or run-local cancellation flag has latched.
fn is_cancelled(global: &AtomicBool, local: &AtomicBool) -> bool {
    global.load(Ordering::Acquire) || local.load(Ordering::Acquire)
}

/// Resolve canonicalized paths that must never be copied recursively into a worker sandbox.
fn collect_excluded_paths(paths: &[&Path]) -> Vec<PathBuf> {
    let mut excluded = Vec::new();
    for path in paths {
        if let Ok(resolved) = path.canonicalize() {
            excluded.push(resolved);
        }
    }
    excluded
}

/// Return whether `kind` represents a regular file (excluding FIFOs, sockets, and device nodes).
#[expect(
    clippy::filetype_is_file,
    reason = "special filesystem entries (FIFOs, sockets, devices) must be skipped rather than copied or read"
)]
fn is_regular_file(kind: fs::FileType) -> bool {
    kind.is_file()
}

/// Return whether `candidate` resolves to any path in `excluded`.
fn is_excluded_path(candidate: &Path, excluded: &[PathBuf]) -> bool {
    if excluded.is_empty() {
        return false;
    }
    candidate
        .canonicalize()
        .is_ok_and(|resolved| excluded.contains(&resolved))
}

/// Materialize an isolated scratch copy of `source_root` into `destination`, skipping `.git`,
/// `.verus-mutants`, workspace `target/` directories, and any excluded path (such as `scratch_root`,
/// `plan.target`, or `campaign.output`) while preserving permissions and literal symlinks.
fn copy_workspace(
    source_root: &Path,
    destination: &Path,
    excluded: &[PathBuf],
    global_cancel: &AtomicBool,
    local_cancel: &AtomicBool,
) -> Result<(), ExecutionError> {
    fs::create_dir_all(destination)?;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        if is_cancelled(global_cancel, local_cancel) {
            return Err(ExecutionError::ParallelCancelled);
        }
        let src_dir = source_root.join(&rel);
        let dst_dir = destination.join(&rel);
        let is_cargo_dir = src_dir.join("Cargo.toml").is_file();
        for dir_entry in fs::read_dir(&src_dir)? {
            if is_cancelled(global_cancel, local_cancel) {
                return Err(ExecutionError::ParallelCancelled);
            }
            let entry = dir_entry?;
            let name = entry.file_name();
            let src_path = entry.path();
            let file_type = entry.file_type()?;
            if name == ".git"
                || name == ".verus-mutants"
                || (file_type.is_dir()
                    && name == "target"
                    && (rel.as_os_str().is_empty() || is_cargo_dir))
            {
                continue;
            }
            if is_excluded_path(&src_path, excluded) {
                continue;
            }
            let child_rel = rel.join(&name);
            let dst_path = dst_dir.join(&name);
            if file_type.is_symlink() {
                let target = fs::read_link(&src_path)?;
                symlink(target, &dst_path)?;
            } else if file_type.is_dir() {
                fs::create_dir_all(&dst_path)?;
                stack.push(child_rel);
            } else if is_regular_file(file_type) {
                let _bytes = fs::copy(&src_path, &dst_path)?;
            } else {
                // Skip FIFOs, sockets, and device nodes when copying a workspace tree.
            }
        }
    }
    Ok(())
}

/// Remove a partially materialized destination path using `symlink_metadata` so symlinks are never followed.
fn remove_existing_path(path: &Path) -> io::Result<()> {
    let Ok(meta) = path.symlink_metadata() else {
        return Ok(());
    };
    if meta.file_type().is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Return whether a symlink inside `source_target` is relative, stays strictly within canonical
/// `target_root`, and does not resolve into any `excluded` subtree.
fn is_safe_target_symlink(link_path: &Path, target_root: &Path, excluded: &[PathBuf]) -> bool {
    let Ok(raw_target) = fs::read_link(link_path) else {
        return false;
    };
    if raw_target.is_absolute() {
        return false;
    }
    link_path.canonicalize().is_ok_and(|resolved| {
        resolved.starts_with(target_root) && !excluded.iter().any(|skip| resolved.starts_with(skip))
    })
}

/// Recursively copy `src` into `dst` while checking cancellation, exclusions, and symlink containment.
fn copy_tree_recursive(
    src: &Path,
    dst: &Path,
    target_root: &Path,
    excluded: &[PathBuf],
    global_cancel: &AtomicBool,
    local_cancel: &AtomicBool,
) -> Result<(), ExecutionError> {
    if is_cancelled(global_cancel, local_cancel) {
        return Err(ExecutionError::ParallelCancelled);
    }
    if is_excluded_path(src, excluded) {
        return Ok(());
    }
    let meta = fs::symlink_metadata(src)?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        if is_safe_target_symlink(src, target_root, excluded) {
            let link_target = fs::read_link(src)?;
            symlink(link_target, dst)?;
        }
        return Ok(());
    }
    if is_regular_file(kind) {
        let _bytes = fs::copy(src, dst)?;
        return Ok(());
    }
    if !kind.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((cur_src, cur_dst)) = stack.pop() {
        if is_cancelled(global_cancel, local_cancel) {
            return Err(ExecutionError::ParallelCancelled);
        }
        for dir_entry in fs::read_dir(&cur_src)? {
            if is_cancelled(global_cancel, local_cancel) {
                return Err(ExecutionError::ParallelCancelled);
            }
            let entry = dir_entry?;
            let child_src = entry.path();
            if is_excluded_path(&child_src, excluded) {
                continue;
            }
            let child_dst = cur_dst.join(entry.file_name());
            let child_type = entry.file_type()?;
            if child_type.is_symlink() {
                if is_safe_target_symlink(&child_src, target_root, excluded) {
                    let link_target = fs::read_link(&child_src)?;
                    symlink(link_target, &child_dst)?;
                }
            } else if child_type.is_dir() {
                fs::create_dir_all(&child_dst)?;
                stack.push((child_src, child_dst));
            } else if is_regular_file(child_type) {
                let _bytes = fs::copy(&child_src, &child_dst)?;
            } else {
                // Skip special filesystem entries inside seeded target trees.
            }
        }
    }
    Ok(())
}

/// Prune any escaping, absolute, or excluded-subtree symlinks inside a freshly cloned target subtree.
fn sanitize_cloned_subtree(
    src_root: &Path,
    dst_root: &Path,
    target_root: &Path,
    excluded: &[PathBuf],
) -> Result<(), ExecutionError> {
    let Ok(meta) = dst_root.symlink_metadata() else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        if !is_safe_target_symlink(src_root, target_root, excluded) {
            fs::remove_file(dst_root)?;
        }
        return Ok(());
    }
    if !meta.file_type().is_dir() {
        return Ok(());
    }
    let mut stack = vec![(src_root.to_path_buf(), dst_root.to_path_buf())];
    while let Some((cur_src, cur_dst)) = stack.pop() {
        for dir_entry in fs::read_dir(&cur_dst)? {
            let entry = dir_entry?;
            let name = entry.file_name();
            let child_dst = entry.path();
            let child_src = cur_src.join(&name);
            let child_type = entry.file_type()?;
            if child_type.is_symlink() {
                if !is_safe_target_symlink(&child_src, target_root, excluded) {
                    fs::remove_file(&child_dst)?;
                }
            } else if child_type.is_dir() {
                stack.push((child_src, child_dst));
            } else {
                // Non-symlink, non-directory entries need no sanitization.
            }
        }
    }
    Ok(())
}

/// Clone one target entry using APFS (`cp -cR`) or Linux reflink (`cp -a --reflink=auto`),
/// falling back to a safe recursive copy when fast cloning is unavailable.
fn clone_target_entry(
    src: &Path,
    dst: &Path,
    target_root: &Path,
    excluded: &[PathBuf],
    global_cancel: &AtomicBool,
    local_cancel: &AtomicBool,
) -> Result<(), ExecutionError> {
    if is_cancelled(global_cancel, local_cancel) {
        return Err(ExecutionError::ParallelCancelled);
    }
    if is_excluded_path(src, excluded) {
        return Ok(());
    }
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        if is_safe_target_symlink(src, target_root, excluded) {
            symlink(fs::read_link(src)?, dst)?;
        }
        return Ok(());
    }
    let has_excluded_inside = excluded.iter().any(|skip| skip.starts_with(src));
    if !has_excluded_inside {
        #[cfg(target_os = "macos")]
        let cp_args = ["-cR"];
        #[cfg(not(target_os = "macos"))]
        let cp_args = ["-a", "--reflink=auto"];
        let cloned = Command::new("cp")
            .args(cp_args)
            .arg(src)
            .arg(dst)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if cloned {
            sanitize_cloned_subtree(src, dst, target_root, excluded)?;
            return Ok(());
        }
        let _cleaned = remove_existing_path(dst);
    }
    copy_tree_recursive(src, dst, target_root, excluded, global_cancel, local_cancel)
}

/// Result of inspecting all local (`source == null`) Cargo packages via `cargo metadata --locked`.
enum LocalPackages {
    /// `Cargo.toml` exists, but `cargo metadata --locked` failed or returned invalid JSON.
    Failed,
    /// `cargo metadata --locked` enumerated every local (`source == null`) package cleanly.
    Loaded {
        /// Whether any local (`source == null`) package or declared path dependency lies outside `canon_root`.
        external_paths: bool,
        /// Every local package and target stem (`-` and `_` spellings) omitted from target seeding.
        stems: BTreeSet<String>,
    },
    /// No `Cargo.toml` exists at the checkout root.
    NoManifest,
}

/// Discover every local (`source == null`) Cargo package, target crate stem (`-` and `_` spellings),
/// and external local path dependency via one `cargo metadata --locked --all-features` query,
/// failing closed on error.
fn collect_local_packages(source_root: &Path, cargo: &Path) -> LocalPackages {
    if !source_root.join("Cargo.toml").is_file() {
        return LocalPackages::NoManifest;
    }
    let canon_root = source_root
        .canonicalize()
        .unwrap_or_else(|_| normalize_lexical(source_root));
    let Ok(output) = Command::new(cargo)
        .current_dir(&canon_root)
        .args([
            "metadata",
            "--locked",
            "--all-features",
            "--format-version",
            "1",
        ])
        .stdin(Stdio::null())
        .output()
    else {
        return LocalPackages::Failed;
    };
    if !output.status.success() {
        return LocalPackages::Failed;
    }
    let Ok(meta) = serde_json::from_slice::<Value>(&output.stdout) else {
        return LocalPackages::Failed;
    };
    let Some(packages) = meta.get("packages").and_then(Value::as_array) else {
        return LocalPackages::Failed;
    };
    let mut external_paths = false;
    let mut stems = BTreeSet::new();
    let mut record = |raw: &str| {
        if !raw.is_empty() {
            let _a = stems.insert(raw.to_owned());
            let _b = stems.insert(raw.replace('-', "_"));
        }
    };
    for pkg in packages {
        if !pkg.get("source").is_none_or(Value::is_null) {
            continue;
        }
        let pkg_dir = pkg
            .get("manifest_path")
            .and_then(Value::as_str)
            .and_then(|raw| Path::new(raw).parent())
            .map(|dir| {
                dir.canonicalize()
                    .unwrap_or_else(|_| normalize_lexical(dir))
            });
        if pkg_dir
            .as_deref()
            .is_some_and(|dir| !dir.starts_with(&canon_root))
        {
            external_paths = true;
        }
        let base = pkg_dir.as_deref().unwrap_or(&canon_root);
        if let Some(deps) = pkg.get("dependencies").and_then(Value::as_array) {
            for dep in deps {
                let Some(raw_path) = dep.get("path").and_then(Value::as_str) else {
                    continue;
                };
                let candidate = Path::new(raw_path);
                let joined = if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    base.join(candidate)
                };
                let resolved = joined
                    .canonicalize()
                    .unwrap_or_else(|_| normalize_lexical(&joined));
                if !resolved.starts_with(&canon_root) {
                    external_paths = true;
                }
            }
        }
        if let Some(name) = pkg.get("name").and_then(Value::as_str) {
            record(name);
        }
        if let Some(targets) = pkg.get("targets").and_then(Value::as_array) {
            for target in targets {
                if let Some(name) = target.get("name").and_then(Value::as_str) {
                    record(name);
                }
            }
        }
    }
    LocalPackages::Loaded {
        external_paths,
        stems,
    }
}

/// Return whether `candidate` matches any stem in `stems` exactly or via `-`/`.` artifact suffix.
fn matches_any_stem(candidate: &str, stems: &BTreeSet<String>) -> bool {
    stems.iter().any(|stem| {
        candidate == stem
            || candidate
                .strip_prefix(stem.as_str())
                .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('.'))
    })
}

/// Return whether a Cargo artifact filename or directory name belongs to a local (`source == null`) crate,
/// matching both the raw name (for `lib`-prefixed crates) and the `lib`-stripped stem.
fn is_workspace_artifact(name: &str, stems: &BTreeSet<String>) -> bool {
    if stems.is_empty() {
        return false;
    }
    matches_any_stem(name, stems)
        || name
            .strip_prefix("lib")
            .is_some_and(|stripped| matches_any_stem(stripped, stems))
}

/// Seed one Cargo profile directory (`target/<profile>` or `target/<triple>/<profile>`),
/// omitting incremental state, locks, examples, and workspace member artifacts/build outputs.
fn seed_profile_dir(
    src_profile: &Path,
    dst_profile: &Path,
    target_root: &Path,
    workspace_stems: &BTreeSet<String>,
    excluded: &[PathBuf],
    global_cancel: &AtomicBool,
    local_cancel: &AtomicBool,
) -> Result<(), ExecutionError> {
    fs::create_dir_all(dst_profile)?;
    for dir_entry in fs::read_dir(src_profile)? {
        if is_cancelled(global_cancel, local_cancel) {
            return Err(ExecutionError::ParallelCancelled);
        }
        let entry = dir_entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if SKIP_TARGET_PROFILE.contains(&name_str.as_ref()) {
            continue;
        }
        let src_child = entry.path();
        if is_excluded_path(&src_child, excluded) {
            continue;
        }
        let dst_child = dst_profile.join(&name);
        if matches!(name_str.as_ref(), "deps" | "build" | ".fingerprint")
            && entry.file_type()?.is_dir()
            && !workspace_stems.is_empty()
        {
            fs::create_dir_all(&dst_child)?;
            for item_entry in fs::read_dir(&src_child)? {
                if is_cancelled(global_cancel, local_cancel) {
                    return Err(ExecutionError::ParallelCancelled);
                }
                let item = item_entry?;
                let item_name = item.file_name();
                if is_workspace_artifact(&item_name.to_string_lossy(), workspace_stems) {
                    continue;
                }
                clone_target_entry(
                    &item.path(),
                    &dst_child.join(&item_name),
                    target_root,
                    excluded,
                    global_cancel,
                    local_cancel,
                )?;
            }
            continue;
        }
        if is_workspace_artifact(&name_str, workspace_stems) {
            continue;
        }
        clone_target_entry(
            &src_child,
            &dst_child,
            target_root,
            excluded,
            global_cancel,
            local_cancel,
        )?;
    }
    Ok(())
}

/// Return whether `dir` looks like a Cargo profile output directory (`deps/`, `.fingerprint/`, or `build/`).
fn is_cargo_profile_dir(dir: &Path) -> bool {
    dir.join("deps").is_dir() || dir.join(".fingerprint").is_dir() || dir.join("build").is_dir()
}

/// Seed an isolated worker `CARGO_TARGET_DIR` from `source_target`, reusing external dependencies
/// while omitting incremental state, locks, workspace member artifacts, and escaping symlinks.
fn seed_target_dir(
    source_target: &Path,
    worker_target: &Path,
    workspace_stems: &BTreeSet<String>,
    excluded: &[PathBuf],
    global_cancel: &AtomicBool,
    local_cancel: &AtomicBool,
) -> Result<(), ExecutionError> {
    if is_cancelled(global_cancel, local_cancel) {
        return Err(ExecutionError::ParallelCancelled);
    }
    fs::create_dir_all(worker_target)?;
    if !source_target.is_dir() {
        return Ok(());
    }
    let target_root = source_target.canonicalize()?;
    for top_entry in fs::read_dir(&target_root)? {
        if is_cancelled(global_cancel, local_cancel) {
            return Err(ExecutionError::ParallelCancelled);
        }
        let top = top_entry?;
        let top_name = top.file_name();
        let top_str = top_name.to_string_lossy();
        if SKIP_TARGET_TOP.contains(&top_str.as_ref()) {
            continue;
        }
        let src_top = top.path();
        if is_excluded_path(&src_top, excluded) {
            continue;
        }
        let dst_top = worker_target.join(&top_name);
        if !top.file_type()?.is_dir() {
            clone_target_entry(
                &src_top,
                &dst_top,
                &target_root,
                excluded,
                global_cancel,
                local_cancel,
            )?;
            continue;
        }
        if is_cargo_profile_dir(&src_top) {
            seed_profile_dir(
                &src_top,
                &dst_top,
                &target_root,
                workspace_stems,
                excluded,
                global_cancel,
                local_cancel,
            )?;
            continue;
        }
        // Handle target/<triple>/<profile>/* (depth 3) cleanly as well.
        fs::create_dir_all(&dst_top)?;
        for nested_entry in fs::read_dir(&src_top)? {
            if is_cancelled(global_cancel, local_cancel) {
                return Err(ExecutionError::ParallelCancelled);
            }
            let nested = nested_entry?;
            let nested_name = nested.file_name();
            let src_nested = nested.path();
            if is_excluded_path(&src_nested, excluded) {
                continue;
            }
            let dst_nested = dst_top.join(&nested_name);
            if nested.file_type()?.is_dir() && is_cargo_profile_dir(&src_nested) {
                seed_profile_dir(
                    &src_nested,
                    &dst_nested,
                    &target_root,
                    workspace_stems,
                    excluded,
                    global_cancel,
                    local_cancel,
                )?;
            } else {
                clone_target_entry(
                    &src_nested,
                    &dst_nested,
                    &target_root,
                    excluded,
                    global_cancel,
                    local_cancel,
                )?;
            }
        }
    }
    Ok(())
}

/// Fingerprint of one directory, regular file, or symlink captured for contamination checks.
#[derive(Clone, Debug, Eq, PartialEq)]
enum EntryDigest {
    /// Directory entry with its Unix `st_mode` permission bits.
    Dir {
        /// Unix permission mode bits (`PermissionsExt::mode()`).
        mode: u32,
    },
    /// Regular file byte length, `DefaultHasher` (SipHash-1-3) digest, and Unix `st_mode` bits.
    File {
        /// 64-bit `DefaultHasher` (SipHash-1-3) digest of the file bytes.
        hash: u64,
        /// Byte length of the file.
        len: u64,
        /// Unix permission mode bits (`PermissionsExt::mode()`).
        mode: u32,
    },
    /// Literal symlink target path.
    Symlink(PathBuf),
}

/// Snapshot all non-`.git`, non-`.verus-mutants`, non-`target` entries (including directories and
/// Unix permission mode bits) inside `worker_source`.
fn snapshot_worker_tree(
    worker_source: &Path,
) -> Result<BTreeMap<PathBuf, EntryDigest>, ExecutionError> {
    let mut snapshot = BTreeMap::new();
    let root_mode = fs::metadata(worker_source)?.permissions().mode();
    let _root_prev = snapshot.insert(PathBuf::new(), EntryDigest::Dir { mode: root_mode });
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = worker_source.join(&rel);
        let is_cargo_dir = dir.join("Cargo.toml").is_file();
        for dir_entry in fs::read_dir(&dir)? {
            let entry = dir_entry?;
            let name = entry.file_name();
            let kind = entry.file_type()?;
            if name == ".git"
                || name == ".verus-mutants"
                || (kind.is_dir()
                    && name == "target"
                    && (rel.as_os_str().is_empty() || is_cargo_dir))
            {
                continue;
            }
            let child_rel = rel.join(&name);
            let child_path = entry.path();
            if kind.is_symlink() {
                let _prev =
                    snapshot.insert(child_rel, EntryDigest::Symlink(fs::read_link(&child_path)?));
            } else if kind.is_dir() {
                let mode = entry.metadata()?.permissions().mode();
                let _prev = snapshot.insert(child_rel.clone(), EntryDigest::Dir { mode });
                stack.push(child_rel);
            } else if is_regular_file(kind) {
                let mode = entry.metadata()?.permissions().mode();
                let bytes = fs::read(&child_path)?;
                let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                let mut hasher = DefaultHasher::new();
                hasher.write(&bytes);
                let _prev = snapshot.insert(
                    child_rel,
                    EntryDigest::File {
                        hash: hasher.finish(),
                        len,
                        mode,
                    },
                );
            } else {
                // Special filesystem entries are outside tracked workspace content.
            }
        }
    }
    Ok(snapshot)
}

/// Lifecycle phase of a single active mutant inside a worker sandbox.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WorkerPhase {
    /// `prepare` acknowledged; awaiting `applied`.
    Applying,
    /// `applied` acknowledged; oracle running; awaiting `restoring`.
    Checking,
    /// `restoring` acknowledged; awaiting `restored`.
    Restoring,
}

/// Declared substitution for one pending mutant assigned to a worker sandbox.
struct PendingEdit {
    /// Workspace-relative path of the mutated source file.
    path: SourcePath,
    /// Byte span, original text, and replacement text for lazy materialization.
    substitution: Arc<SourceSubstitution>,
}

/// Active mutant state tracked by one worker's lifecycle supervisor.
struct ActiveWorkerEdit {
    /// Mutant identifier currently active in this worker sandbox.
    id: MutantId,
    /// Lazily materialized mutated file bytes after applying the declared substitution.
    mutated: Vec<u8>,
    /// Shared original unmutated file bytes.
    original: Arc<[u8]>,
    /// Workspace-relative path of the mutated source file.
    path: SourcePath,
    /// Current lifecycle phase.
    phase: WorkerPhase,
}

/// Per-worker lifecycle supervisor validating exact edits and source cleanliness inside `worker_source`.
struct WorkerSupervisor<'run> {
    /// Currently active mutant in this worker sandbox.
    active: Option<ActiveWorkerEdit>,
    /// Baseline file fingerprint snapshot used to detect cross-mutant contamination.
    baseline_tree: BTreeMap<PathBuf, EntryDigest>,
    /// Shared campaign journal receiving lifecycle events (`prepare`..`restored`).
    journal: &'run Journal,
    /// Shared unmutated bytes per unique source path.
    originals: BTreeMap<SourcePath, Arc<[u8]>>,
    /// Remaining unstarted mutants assigned to this worker.
    pending: BTreeMap<MutantId, PendingEdit>,
    /// Zero-based worker index.
    worker: usize,
    /// Isolated worker source directory.
    worker_source: &'run Path,
}

impl<'run> WorkerSupervisor<'run> {
    /// Capture shared original file bytes, validate declared original slices, and snapshot `worker_source`.
    fn new(
        worker: usize,
        worker_source: &'run Path,
        shard: &[Challenge],
        journal: &'run Journal,
    ) -> Result<Self, ExecutionError> {
        let mut originals: BTreeMap<SourcePath, Arc<[u8]>> = BTreeMap::new();
        let mut pending = BTreeMap::new();
        for item in shard {
            let original = if let Some(cached) = originals.get(&item.candidate.file) {
                Arc::clone(cached)
            } else {
                let loaded = Arc::<[u8]>::from(fs::read(worker_source.join(&item.candidate.file))?);
                let _prev = originals.insert(item.candidate.file.clone(), Arc::clone(&loaded));
                loaded
            };
            let substitution = &item.candidate.substitution;
            let range = substitution.span().range();
            if original.get(range) != Some(substitution.original().as_bytes()) {
                return Err(ExecutionError::ParallelLifecycle {
                    detail: format!(
                        "captured bytes differ for {} in {}",
                        item.candidate.id, item.candidate.file
                    ),
                    worker,
                });
            }
            if pending
                .insert(
                    item.candidate.id.clone(),
                    PendingEdit {
                        path: item.candidate.file.clone(),
                        substitution: Arc::clone(substitution),
                    },
                )
                .is_some()
            {
                return Err(ExecutionError::DuplicateChallenge);
            }
        }
        let baseline_tree = snapshot_worker_tree(worker_source)?;
        Ok(Self {
            active: None,
            baseline_tree,
            journal,
            originals,
            pending,
            worker,
            worker_source,
        })
    }

    /// Build a worker-scoped lifecycle error.
    const fn err(&self, detail: String) -> ExecutionError {
        ExecutionError::ParallelLifecycle {
            detail,
            worker: self.worker,
        }
    }

    /// Confirm the file on disk matches `expected` bytes.
    fn confirm_bytes(
        &self,
        path: &SourcePath,
        expected: &[u8],
        phase: LifecyclePhase,
        id: &MutantId,
    ) -> Result<(), ExecutionError> {
        let actual = fs::read(self.worker_source.join(path))?;
        if actual != expected {
            return Err(self.err(format!(
                "{} bytes mismatch for {id} at {path}",
                phase.as_str()
            )));
        }
        Ok(())
    }

    /// Confirm no non-target file in `worker_source` was modified, created, or deleted between mutants.
    fn verify_clean_tree(&self) -> Result<(), ExecutionError> {
        let observed = snapshot_worker_tree(self.worker_source)?;
        if observed != self.baseline_tree {
            return Err(self.err(String::from("worker source contaminated between mutations")));
        }
        Ok(())
    }

    /// Validate one lifecycle transition, confirm bytes and cleanliness, and append the event to `journal`.
    fn observe(&mut self, phase: LifecyclePhase, id: &MutantId) -> Result<(), ExecutionError> {
        let worker = self.worker;
        let path = match phase {
            LifecyclePhase::Prepare if self.active.is_none() => {
                self.verify_clean_tree()?;
                let edit =
                    self.pending
                        .remove(id)
                        .ok_or_else(|| ExecutionError::ParallelLifecycle {
                            detail: format!("unexpected mutant id {id}"),
                            worker,
                        })?;
                let original = self
                    .originals
                    .get(&edit.path)
                    .map(Arc::clone)
                    .ok_or_else(|| {
                        self.err(format!("missing cached original for {}", edit.path))
                    })?;
                self.confirm_bytes(&edit.path, &original, phase, id)?;
                let mut mutated = original.to_vec();
                let range = edit.substitution.span().range();
                mutated.splice(
                    range,
                    edit.substitution.replacement().as_bytes().iter().copied(),
                );
                let path = edit.path.clone();
                self.active = Some(ActiveWorkerEdit {
                    id: id.clone(),
                    mutated,
                    original,
                    path: edit.path,
                    phase: WorkerPhase::Applying,
                });
                path
            }
            LifecyclePhase::Applied | LifecyclePhase::Restoring | LifecyclePhase::Restored => {
                let current = self
                    .active
                    .as_mut()
                    .filter(|active| &active.id == id)
                    .ok_or_else(|| ExecutionError::ParallelLifecycle {
                        detail: format!("unexpected {} for {id}", phase.as_str()),
                        worker,
                    })?;
                let path = current.path.clone();
                match (current.phase, phase) {
                    (WorkerPhase::Applying, LifecyclePhase::Applied) => {
                        let expected = current.mutated.clone();
                        self.confirm_bytes(&path, &expected, phase, id)?;
                        if let Some(active) = self.active.as_mut() {
                            active.phase = WorkerPhase::Checking;
                        }
                    }
                    (WorkerPhase::Checking, LifecyclePhase::Restoring) => {
                        let expected = current.mutated.clone();
                        self.confirm_bytes(&path, &expected, phase, id)?;
                        if let Some(active) = self.active.as_mut() {
                            active.phase = WorkerPhase::Restoring;
                        }
                    }
                    (WorkerPhase::Restoring, LifecyclePhase::Restored) => {
                        let expected = Arc::clone(&current.original);
                        self.confirm_bytes(&path, &expected, phase, id)?;
                        self.active = None;
                        self.verify_clean_tree()?;
                    }
                    _ => {
                        return Err(ExecutionError::ParallelLifecycle {
                            detail: format!("out-of-order {} for {id}", phase.as_str()),
                            worker,
                        });
                    }
                }
                path
            }
            LifecyclePhase::Prepare => {
                return Err(ExecutionError::ParallelLifecycle {
                    detail: format!("unexpected {} for {id}", phase.as_str()),
                    worker,
                });
            }
        };
        let details = json!({"path": path, "worker": worker});
        let event = match phase {
            LifecyclePhase::Restored => crate::JournalEvent::Restored {
                details,
                mutant: id.clone(),
            },
            LifecyclePhase::Applied | LifecyclePhase::Prepare | LifecyclePhase::Restoring => {
                crate::JournalEvent::activity(phase.as_str(), Some(id), details)?
            }
        };
        self.journal.record(&event)?;
        Ok(())
    }

    /// Receive and acknowledge one synchronous lifecycle message from a worker runner.
    fn serve(
        &mut self,
        mut stream: UnixStream,
        global_cancel: &AtomicBool,
        local_cancel: &AtomicBool,
    ) -> Result<(), ExecutionError> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_millis(100)))?;
        let mut input = (&stream).take(MESSAGE_LIMIT);
        let mut message = Vec::new();
        let mut chunk = [0; 4096];
        let began = Instant::now();
        loop {
            if is_cancelled(global_cancel, local_cancel) {
                return Err(ExecutionError::ParallelCancelled);
            }
            if Duration::from_secs(MESSAGE_TIMEOUT_SECS)
                .checked_sub(began.elapsed())
                .is_none()
            {
                return Err(self.err(String::from("lifecycle callback timed out")));
            }
            match input.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => message.extend(chunk.iter().take(count)),
                Err(source)
                    if matches!(
                        source.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) => {}
                Err(source) => return Err(ExecutionError::Io(source)),
            }
        }
        let (phase, id): (LifecyclePhase, MutantId) = match serde_json::from_slice(&message) {
            Ok(parsed) => parsed,
            Err(source) => {
                let err = ExecutionError::from(source);
                let _sent = stream.write_all(crate::format_error_chain(&err).as_bytes());
                return Err(err);
            }
        };
        match self.observe(phase, &id) {
            Ok(()) => {
                stream.write_all(b"ok")?;
                Ok(())
            }
            Err(err) => {
                let _sent = stream.write_all(crate::format_error_chain(&err).as_bytes());
                Err(err)
            }
        }
    }
}

/// Read the complete captured stream from a temporary file back into memory.
#[expect(
    clippy::verbose_file_reads,
    reason = "reading an anonymous tempfile handle that has no filesystem path"
)]
fn read_capture(mut file: File) -> Result<Vec<u8>, ExecutionError> {
    file.rewind()?;
    let mut out = Vec::new();
    let _read = file.read_to_end(&mut out)?;
    Ok(out)
}

/// How the shared baseline runs for each package before workers spawn.
enum BaselineRunner<'cfg> {
    /// Invoke `rti __oracle <dir> baseline <pkg>` in its own process group with a hard timeout.
    Subprocess {
        /// Executable invoked for `__oracle`.
        exe: &'cfg Path,
        /// Optional explicit timeout override (defaults to `.verus-mutants.toml` or 240s).
        timeout_override: Option<Duration>,
    },
    /// Direct in-process call against explicit Cargo and Verus executables (used by unit fixtures).
    #[cfg(test)]
    InProcess {
        /// Fake Cargo executable path.
        cargo: &'cfg Path,
        /// Fake Verus verifier executable path.
        verifier: &'cfg Path,
    },
}

/// Shared immutable inputs passed to every parallel worker thread.
struct WorkerShared<'ctx> {
    /// Original campaign context loaded from `campaign.json`.
    campaign: &'ctx Campaign,
    /// Process-wide signal cancellation flag.
    global_cancel: &'ctx AtomicBool,
    /// Shared campaign journal.
    journal: &'ctx Journal,
    /// Executable invoked for `VERUS_MUTANTS_LIFECYCLE`.
    lifecycle_exe: &'ctx Path,
    /// Run-local cancellation flag latched when any worker fails or panics.
    local_cancel: &'ctx AtomicBool,
    /// Validated parallel plan with target path and concurrency budget.
    plan: &'ctx ParallelPlan,
    /// Optional explicit mutation runner path from `RTI_MUTANTS`.
    runner_override: Option<&'ctx OsString>,
    /// Shared RAII scratch root holding isolated per-worker subdirectories.
    scratch_root: &'ctx Path,
    /// Canonicalized paths excluded from target seeding (excludes `scratch_root` and `campaign.output`).
    target_excluded: &'ctx [PathBuf],
    /// Canonicalized paths excluded from workspace copying (also excludes `plan.target`).
    workspace_excluded: &'ctx [PathBuf],
    /// Workspace member crate/package stems excluded from target artifact seeding.
    workspace_stems: &'ctx BTreeSet<String>,
}

/// Supervise one worker's `cargo-verus-mutants` subprocess using an injectable exit-poll predicate.
fn supervise_worker_with_poll(
    supervisor: &mut WorkerSupervisor<'_>,
    listener: &UnixListener,
    child: &mut WorkerChildGuard,
    global_cancel: &AtomicBool,
    local_cancel: &AtomicBool,
    mut poll: impl FnMut(&Child) -> Result<bool, ExecutionError>,
) -> Result<ExitStatus, ExecutionError> {
    loop {
        if is_cancelled(global_cancel, local_cancel) {
            let _status = child.stop_and_reap();
            return Err(ExecutionError::ParallelCancelled);
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if let Err(err) = supervisor.serve(stream, global_cancel, local_cancel) {
                    let _status = child.stop_and_reap();
                    return Err(err);
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {}
            Err(err) => {
                let _status = child.stop_and_reap();
                return Err(ExecutionError::Io(err));
            }
        }
        match child.exited_without_reaping_with_poll(&mut poll) {
            Ok(true) => {
                while let Ok((stream, _)) = listener.accept() {
                    if let Err(err) = supervisor.serve(stream, global_cancel, local_cancel) {
                        let _status = child.finish_exited();
                        return Err(err);
                    }
                }
                return child.finish_exited();
            }
            Ok(false) => {}
            Err(err) => {
                let _status = child.stop_and_reap();
                return Err(err);
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Supervise one worker's `cargo-verus-mutants` subprocess until exit, cancellation, or error.
fn supervise_worker(
    supervisor: &mut WorkerSupervisor<'_>,
    listener: &UnixListener,
    child: &mut WorkerChildGuard,
    global_cancel: &AtomicBool,
    local_cancel: &AtomicBool,
) -> Result<ExitStatus, ExecutionError> {
    supervise_worker_with_poll(
        supervisor,
        listener,
        child,
        global_cancel,
        local_cancel,
        child_exited_without_reaping,
    )
}

/// Copy a worker-local mutant failure log under `<campaign.output>/worker-logs/worker-N/`
/// prefixed with `{parsed_id}-` and rewrite `row["log"]` so diagnostics survive scratch cleanup.
fn preserve_worker_log(
    row: &mut Value,
    parsed_id: &MutantId,
    worker: usize,
    worker_source: &Path,
    campaign_output: &Path,
) -> Result<(), ExecutionError> {
    let Some(raw_log) = row.get("log").and_then(Value::as_str) else {
        return Ok(());
    };
    let candidate = Path::new(raw_log);
    let source_path = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        worker_source.join(candidate)
    };
    if !source_path.is_file() {
        return Ok(());
    }
    let file_name = source_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("worker.log");
    let dest_dir = campaign_output
        .join("worker-logs")
        .join(format!("worker-{worker}"));
    fs::create_dir_all(&dest_dir)?;
    let dest_path = dest_dir.join(format!("{parsed_id}-{file_name}"));
    let _copied = fs::copy(&source_path, &dest_path)?;
    if let Some(obj) = row.as_object_mut() {
        let _prev = obj.insert(
            String::from("log"),
            Value::String(dest_path.to_string_lossy().into_owned()),
        );
    }
    Ok(())
}

/// Best-effort copy of any worker failure/baseline logs under `worker_source/target/verus-mutants/logs`
/// into `<campaign.output>/worker-logs/worker-N/` before scratch cleanup runs on an error path.
fn preserve_worker_failure_logs(worker: usize, worker_source: &Path, campaign_output: &Path) {
    let log_dir = worker_source.join("target/verus-mutants/logs");
    let Ok(entries) = fs::read_dir(&log_dir) else {
        return;
    };
    let dest_dir = campaign_output
        .join("worker-logs")
        .join(format!("worker-{worker}"));
    if fs::create_dir_all(&dest_dir).is_err() {
        return;
    }
    for dir_entry in entries {
        let Ok(entry) = dir_entry else {
            continue;
        };
        if entry.file_type().is_ok_and(is_regular_file) {
            let _copied = fs::copy(entry.path(), dest_dir.join(entry.file_name()));
        }
    }
}

/// Parse one worker's JSON report, verifying schema, exact shard membership, exact exit code, and logs.
fn parse_worker_results(
    report: &Output,
    shard: &[Challenge],
    worker: usize,
    worker_source: &Path,
    campaign_output: &Path,
) -> Result<Vec<Value>, ExecutionError> {
    let parsed: Value = serde_json::from_slice(&report.stdout).map_err(|source| {
        ExecutionError::RunnerReportParse {
            diagnostic: diagnostic(report),
            source,
        }
    })?;
    if parsed.get("schema_version").and_then(Value::as_u64) != Some(REPORT_VERSION) {
        return Err(ExecutionError::InvalidRunnerReport {
            diagnostic: diagnostic(report),
        });
    }
    let mut rows = parsed
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .ok_or(ExecutionError::MissingRunnerResults)?;
    let mut expected: BTreeSet<&MutantId> = shard.iter().map(|item| &item.candidate.id).collect();
    let mut all_proof_killed = true;
    for row in &mut rows {
        let raw_id = row
            .pointer("/mutant/id")
            .and_then(Value::as_str)
            .ok_or(ExecutionError::MissingMutantId)?;
        let parsed_id = MutantId::try_new(raw_id.to_owned())
            .map_err(|_err| ExecutionError::UnexpectedOrDuplicateResult)?;
        if !expected.remove(&parsed_id) {
            return Err(ExecutionError::UnexpectedOrDuplicateResult);
        }
        let outcome = row
            .get("outcome")
            .and_then(Value::as_str)
            .ok_or(ExecutionError::MissingRunnerOutcome)?;
        if outcome != "killed-by-proof" {
            all_proof_killed = false;
        }
        preserve_worker_log(row, &parsed_id, worker, worker_source, campaign_output)?;
    }
    if !expected.is_empty() {
        return Err(ExecutionError::MissingMutantResults {
            ids: expected.into_iter().cloned().collect(),
        });
    }
    let expected_exit = if all_proof_killed {
        i32::from(EXIT_PASS)
    } else {
        i32::from(EXIT_FINDINGS)
    };
    if report.status.code() != Some(expected_exit) {
        return Err(ExecutionError::RunnerExitDisagrees);
    }
    Ok(rows)
}

/// Materialize a worker's isolated source copy, seeded target, `run/campaign.json`, and config.
fn prepare_worker_sandbox(
    worker_root: &Path,
    shard: &[Challenge],
    ctx: &WorkerShared<'_>,
) -> Result<(PathBuf, PathBuf, PathBuf), ExecutionError> {
    let worker_source = worker_root.join("source");
    let worker_target = worker_root.join("target");
    let worker_run = worker_root.join("run");
    copy_workspace(
        &ctx.campaign.root,
        &worker_source,
        ctx.workspace_excluded,
        ctx.global_cancel,
        ctx.local_cancel,
    )?;
    seed_target_dir(
        &ctx.plan.target,
        &worker_target,
        ctx.workspace_stems,
        ctx.target_excluded,
        ctx.global_cancel,
        ctx.local_cancel,
    )?;
    fs::create_dir_all(&worker_run)?;
    let worker_campaign = Campaign {
        root: worker_source.clone(),
        tree: ctx.campaign.tree.clone(),
        output: ctx.campaign.output.clone(),
        selected: shard.to_vec(),
    };
    fs::write(
        worker_run.join("campaign.json"),
        serde_json::to_vec(&worker_campaign)?,
    )?;
    let config = write_worker_config(&worker_source, &worker_run, ctx.plan.budget.workers())?;
    Ok((worker_source, worker_target, config))
}

/// Execute one isolated worker shard inside its own scratch clone and per-worker target directory.
fn run_worker(
    worker: usize,
    shard: &[Challenge],
    ctx: &WorkerShared<'_>,
) -> Result<Vec<Value>, ExecutionError> {
    let worker_root = ctx.scratch_root.join(format!("worker-{worker}"));
    let (worker_source, worker_target, config) = prepare_worker_sandbox(&worker_root, shard, ctx)?;
    let mut supervisor = WorkerSupervisor::new(worker, &worker_source, shard, ctx.journal)?;
    // Use short `/tmp/rti-t-XXXXXX` worker `TMPDIR` so Unix sockets under `<tempdir>/server.sock`
    // stay well under macOS's 103-byte `SUN_LEN` limit while remaining RAII-owned for cleanup.
    let worker_tmp = tempfile::Builder::new()
        .prefix("rti-t-")
        .tempdir_in("/tmp")?;
    let sock_dir = tempfile::Builder::new()
        .prefix("rti-w-")
        .tempdir_in("/tmp")?;
    let socket = sock_dir.path().join("hook");
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    let stdout_file = tempfile::tempfile()?;
    let stderr_file = tempfile::tempfile()?;
    let mut command = runner(
        &worker_source,
        RunnerAction::Run,
        &config,
        ctx.runner_override.cloned(),
        Some(ctx.plan.budget.verus_threads()),
    )?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file.try_clone()?))
        .stderr(Stdio::from(stderr_file.try_clone()?))
        .env("CARGO_TARGET_DIR", &worker_target)
        .env("CARGO_BUILD_BUILD_DIR", &worker_target)
        .env(
            "CARGO_BUILD_JOBS",
            ctx.plan.budget.verus_threads().to_string(),
        )
        .env("RTI_RUN_DIR", &ctx.campaign.output)
        .env("TMPDIR", worker_tmp.path())
        .env("VERUS_MUTANTS_LIFECYCLE", ctx.lifecycle_exe)
        .env(LIFECYCLE_SOCKET, &socket)
        .args(["--in-place", "--jobs", "1"]);
    for item in shard {
        command.arg(format!("--mutant={}", item.candidate.id));
    }
    let mut child = WorkerChildGuard::new(
        command.process_group(0).spawn()?,
        Duration::from_secs(STOP_GRACE_SECS),
    );
    let supervised = supervise_worker(
        &mut supervisor,
        &listener,
        &mut child,
        ctx.global_cancel,
        ctx.local_cancel,
    );
    drop(listener);
    let status = match supervised {
        Ok(exit) => exit,
        Err(err) => {
            preserve_worker_failure_logs(worker, &worker_source, &ctx.campaign.output);
            return Err(err);
        }
    };
    let output = Output {
        status,
        stdout: read_capture(stdout_file)?,
        stderr: read_capture(stderr_file)?,
    };
    if supervisor.active.is_some() || !supervisor.pending.is_empty() {
        preserve_worker_failure_logs(worker, &worker_source, &ctx.campaign.output);
        return Err(ExecutionError::ParallelLifecycle {
            detail: format!(
                "worker exited before restoring every assigned mutant (active={}, pending={}, stderr={})",
                supervisor.active.is_some(),
                supervisor.pending.len(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            worker,
        });
    }
    let parsed = parse_worker_results(&output, shard, worker, &worker_source, &ctx.campaign.output);
    let tmp_cleanup = worker_tmp.close();
    let sock_cleanup = sock_dir.close();
    if parsed.is_err() {
        preserve_worker_failure_logs(worker, &worker_source, &ctx.campaign.output);
    }
    let rows = parsed?;
    tmp_cleanup?;
    sock_cleanup?;
    Ok(rows)
}

/// Merge per-worker result rows into one deterministic `mutant.id`-sorted array and overall exit flag.
fn merge_worker_reports(
    worker_results: Vec<Vec<Value>>,
) -> Result<(Vec<Value>, bool), ExecutionError> {
    let mut keyed: Vec<(String, Value)> = Vec::new();
    for rows in worker_results {
        for row in rows {
            let id = row
                .pointer("/mutant/id")
                .and_then(Value::as_str)
                .ok_or(ExecutionError::MissingMutantId)?
                .to_owned();
            keyed.push((id, row));
        }
    }
    keyed.sort_by(|left, right| left.0.cmp(&right.0));
    let merged: Vec<Value> = keyed.into_iter().map(|(_, row)| row).collect();
    let all_proof_killed = merged
        .iter()
        .all(|row| row.get("outcome").and_then(Value::as_str) == Some("killed-by-proof"));
    Ok((merged, all_proof_killed))
}

/// Resolve the configured shared baseline timeout from `.verus-mutants.toml`, defaulting to 240s.
fn baseline_timeout(root: &Path) -> Result<Duration, ExecutionError> {
    let config_path = root.join(".verus-mutants.toml");
    if !config_path.try_exists()? {
        return Ok(Duration::from_secs(DEFAULT_BASELINE_TIMEOUT_SECS));
    }
    let parsed: toml::Table = fs::read_to_string(config_path)?
        .parse()
        .map_err(|source| ExecutionError::Discovery(DiscoveryError::TomlDeserialize(source)))?;
    let verification = parsed.get("verification").and_then(toml::Value::as_table);
    let secs = verification
        .and_then(|table| table.get("baseline_timeout_seconds"))
        .and_then(toml::Value::as_integer)
        .or_else(|| {
            verification
                .and_then(|table| table.get("timeout_seconds"))
                .and_then(toml::Value::as_integer)
        })
        .and_then(|raw| u64::try_from(raw).ok())
        .unwrap_or(DEFAULT_BASELINE_TIMEOUT_SECS);
    Ok(Duration::from_secs(secs))
}

/// Wait for a shared baseline subprocess with hard timeout and cancellation support.
fn run_baseline_subprocess(
    exe: &Path,
    directory: &Path,
    campaign: &Campaign,
    plan: &ParallelPlan,
    package: &PackageName,
    timeout: Duration,
    cancel: (&AtomicBool, &AtomicBool),
) -> Result<(), ExecutionError> {
    let (global_cancel, local_cancel) = cancel;
    let stdout_file = tempfile::tempfile()?;
    let stderr_file = tempfile::tempfile()?;
    let mut command = Command::new(exe);
    command
        .current_dir(&campaign.root)
        .args(["__oracle"])
        .arg(directory)
        .args(["baseline", package.as_str()])
        .env("CARGO_TARGET_DIR", &plan.target)
        .env("CARGO_BUILD_BUILD_DIR", &plan.target)
        .env("RTI_RUN_DIR", &campaign.output)
        .env("RTI_VERUS_THREADS", plan.budget.jobs().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file.try_clone()?))
        .stderr(Stdio::from(stderr_file.try_clone()?));
    let mut child = WorkerChildGuard::new(
        command.process_group(0).spawn()?,
        Duration::from_secs(STOP_GRACE_SECS),
    );
    let started = Instant::now();
    loop {
        if is_cancelled(global_cancel, local_cancel) {
            let _status = child.stop_and_reap();
            return Err(ExecutionError::ParallelCancelled);
        }
        if child.exited_without_reaping()? {
            let status = child.finish_exited()?;
            if status.success() {
                return Ok(());
            }
            let output = Output {
                status,
                stdout: read_capture(stdout_file)?,
                stderr: read_capture(stderr_file)?,
            };
            return Err(ExecutionError::InvalidRunnerReport {
                diagnostic: diagnostic(&output),
            });
        }
        if timeout.checked_sub(started.elapsed()).is_none() {
            let _status = child.stop_and_reap();
            return Err(ExecutionError::BaselineTimedOut {
                package: package.clone(),
                timeout_secs: timeout.as_secs(),
            });
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Run the single shared baseline across every distinct package represented in `campaign.selected`.
fn run_shared_baseline(
    directory: &Path,
    campaign: &Campaign,
    plan: &ParallelPlan,
    baseline_runner: &BaselineRunner<'_>,
    global_cancel: &AtomicBool,
    local_cancel: &AtomicBool,
) -> Result<(), ExecutionError> {
    let packages: BTreeSet<&PackageName> = campaign
        .selected
        .iter()
        .map(|item| &item.candidate.package)
        .collect();
    for package in packages {
        if is_cancelled(global_cancel, local_cancel) {
            return Err(ExecutionError::ParallelCancelled);
        }
        match *baseline_runner {
            BaselineRunner::Subprocess {
                exe,
                timeout_override,
            } => {
                let timeout = match timeout_override {
                    Some(explicit) => explicit,
                    None => baseline_timeout(&campaign.root)?,
                };
                run_baseline_subprocess(
                    exe,
                    directory,
                    campaign,
                    plan,
                    package,
                    timeout,
                    (global_cancel, local_cancel),
                )?;
            }
            #[cfg(test)]
            BaselineRunner::InProcess { cargo, verifier } => {
                let mut sink = Vec::new();
                let request = OracleRequest::Baseline(package.clone());
                oracle_with(
                    directory,
                    &request,
                    cargo,
                    verifier,
                    Some(plan.budget.jobs()),
                    &mut sink,
                )?;
            }
        }
    }
    Ok(())
}

/// Spawn all worker threads, cancel siblings on any error or panic, and prioritize substantive
/// worker errors over cancellation unless process-wide cancellation latched.
fn execute_worker_pool(
    shards: &[Vec<Challenge>],
    shared: &WorkerShared<'_>,
) -> Result<Vec<Vec<Value>>, ExecutionError> {
    let outcomes: Vec<Result<Vec<Value>, ExecutionError>> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(shards.len());
        for (worker, shard) in shards.iter().enumerate() {
            handles.push(scope.spawn(move || {
                let mut cancel_guard = CancelOnDrop::new(shared.local_cancel);
                let outcome = run_worker(worker, shard, shared);
                if outcome.is_ok() {
                    cancel_guard.disarm();
                }
                outcome
            }));
        }
        let mut collected = Vec::with_capacity(handles.len());
        for (worker, handle) in handles.into_iter().enumerate() {
            let outcome = match handle.join() {
                Ok(res) => res,
                Err(_panic) => {
                    shared.local_cancel.store(true, Ordering::Release);
                    Err(ExecutionError::ParallelWorkerPanicked { worker })
                }
            };
            collected.push(outcome);
        }
        collected
    });
    let mut results = Vec::with_capacity(outcomes.len());
    let mut first_substantive: Option<ExecutionError> = None;
    let mut saw_cancelled = false;
    for outcome in outcomes {
        match outcome {
            Ok(rows) => results.push(rows),
            Err(ExecutionError::ParallelCancelled) => saw_cancelled = true,
            Err(err) => {
                if first_substantive.is_none() {
                    first_substantive = Some(err);
                }
            }
        }
    }
    if shared.global_cancel.load(Ordering::Acquire) {
        return Err(ExecutionError::ParallelCancelled);
    }
    if let Some(err) = first_substantive {
        return Err(err);
    }
    if saw_cancelled {
        return Err(ExecutionError::ParallelCancelled);
    }
    Ok(results)
}

/// Run the supervised parallel mutation coordinator for `directory`, emitting one merged JSON report.
///
/// # Errors
///
/// Returns [`ExecutionError`] on invalid plan state, baseline failure, worker failure, or interruption.
#[inline]
pub fn parallel_coordinator(directory: &Path) -> Result<ExitCode, ExecutionError> {
    let cancel = arm_interrupts()?;
    let lifecycle_exe = env::current_exe()?;
    let runner_override = env::var_os("RTI_MUTANTS");
    let baseline_runner = BaselineRunner::Subprocess {
        exe: &lifecycle_exe,
        timeout_override: None,
    };
    parallel_coordinator_with(
        directory,
        Path::new("cargo"),
        &baseline_runner,
        runner_override.as_ref(),
        &lifecycle_exe,
        cancel,
        &mut io::stdout().lock(),
    )
}

/// Execute the parallel coordinator against explicit executables, baseline runner, cancel flag, and sink.
fn parallel_coordinator_with(
    directory: &Path,
    cargo: &Path,
    baseline_runner: &BaselineRunner<'_>,
    runner_override: Option<&OsString>,
    lifecycle_exe: &Path,
    global_cancel: &AtomicBool,
    out: &mut impl Write,
) -> Result<ExitCode, ExecutionError> {
    let campaign: Campaign = serde_json::from_slice(&fs::read(directory.join("campaign.json"))?)?;
    if campaign.selected.is_empty() {
        return Err(ExecutionError::EmptySelection);
    }
    let plan = ParallelPlan::load(directory, campaign.selected.len())?;
    let mut seen: BTreeSet<&MutantId> = BTreeSet::new();
    for item in &campaign.selected {
        if !seen.insert(&item.candidate.id) {
            return Err(ExecutionError::DuplicateChallenge);
        }
    }
    let local_cancel = AtomicBool::new(false);
    if is_cancelled(global_cancel, &local_cancel) {
        return Err(ExecutionError::ParallelCancelled);
    }
    let journal = Journal::open(&campaign.output, &campaign.tree)?;
    run_shared_baseline(
        directory,
        &campaign,
        &plan,
        baseline_runner,
        global_cancel,
        &local_cancel,
    )?;
    if is_cancelled(global_cancel, &local_cancel) {
        return Err(ExecutionError::ParallelCancelled);
    }
    let workspace_stems = match collect_local_packages(&campaign.root, cargo) {
        LocalPackages::NoManifest => BTreeSet::new(),
        LocalPackages::Loaded {
            external_paths: _ext,
            stems,
        } => stems,
        LocalPackages::Failed => {
            return Err(ExecutionError::ParallelLifecycle {
                detail: String::from(
                    "failed to inspect local Cargo packages via cargo metadata --locked --all-features",
                ),
                worker: 0,
            });
        }
    };
    let scratch = tempfile::Builder::new().prefix("rti-parallel-").tempdir()?;
    let scratch_root = scratch.path().canonicalize()?;
    let workspace_excluded =
        collect_excluded_paths(&[&scratch_root, &plan.target, &campaign.output]);
    let target_excluded = collect_excluded_paths(&[&scratch_root, &campaign.output]);
    let shards = partition_shards(&campaign.selected, plan.budget.workers());
    let shared = WorkerShared {
        campaign: &campaign,
        global_cancel,
        journal: &journal,
        lifecycle_exe,
        local_cancel: &local_cancel,
        plan: &plan,
        runner_override,
        scratch_root: &scratch_root,
        target_excluded: &target_excluded,
        workspace_excluded: &workspace_excluded,
        workspace_stems: &workspace_stems,
    };
    let worker_results = execute_worker_pool(&shards, &shared);
    let cleanup = scratch.close();
    let rows = worker_results?;
    cleanup?;
    let (merged, native_passed) = merge_worker_reports(rows)?;
    serde_json::to_writer(
        &mut *out,
        &json!({
            "schema_version": REPORT_VERSION,
            "results": merged,
        }),
    )?;
    writeln!(out)?;
    Ok(ExitCode::from(if native_passed {
        EXIT_PASS
    } else {
        EXIT_FINDINGS
    }))
}

#[cfg(test)]
mod tests {
    //! Deterministic boundary tests for mutation concurrency scheduling and parallel workers.

    mod parallel_budget {
        //! Direct unit checks for `ParallelBudget` construction and accessors.

        mod try_new {
            #![expect(
                clippy::expect_used,
                reason = "constant positive counts construct valid NonZeroUsize inputs"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;

            fn nz(value: usize) -> NonZeroUsize {
                NonZeroUsize::new(value).expect("positive")
            }

            #[test]
            fn validates_bounds_and_rejects_underflow_overflow_and_oversubscription() {
                let valid =
                    ParallelBudget::try_new(nz(8), 5, nz(4), nz(2)).expect("valid 4x2 <= 8");
                assert_eq!(valid.jobs(), nz(8));
                assert_eq!(valid.workers(), nz(4));
                assert_eq!(valid.verus_threads(), nz(2));
                assert!(ParallelBudget::try_new(nz(4), 4, nz(1), nz(1)).is_none());
                assert!(ParallelBudget::try_new(nz(4), 2, nz(3), nz(1)).is_none());
                assert!(ParallelBudget::try_new(nz(4), 4, nz(2), nz(3)).is_none());
                assert!(
                    ParallelBudget::try_new(nz(usize::MAX), usize::MAX, nz(usize::MAX), nz(2))
                        .is_none()
                );
            }
        }

        mod jobs {
            #![expect(
                clippy::expect_used,
                reason = "constant positive counts construct valid NonZeroUsize inputs"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;

            #[test]
            fn returns_configured_total_jobs() {
                let jobs = NonZeroUsize::new(6).expect("6");
                let workers = NonZeroUsize::new(3).expect("3");
                let threads = NonZeroUsize::new(2).expect("2");
                let budget = ParallelBudget::try_new(jobs, 3, workers, threads).expect("valid");
                assert_eq!(budget.jobs(), jobs);
            }
        }

        mod workers {
            #![expect(
                clippy::expect_used,
                reason = "constant positive counts construct valid NonZeroUsize inputs"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;

            #[test]
            fn returns_configured_worker_count() {
                let jobs = NonZeroUsize::new(6).expect("6");
                let workers = NonZeroUsize::new(3).expect("3");
                let threads = NonZeroUsize::new(2).expect("2");
                let budget = ParallelBudget::try_new(jobs, 5, workers, threads).expect("valid");
                assert_eq!(budget.workers(), workers);
            }
        }

        mod verus_threads {
            #![expect(
                clippy::expect_used,
                reason = "constant positive counts construct valid NonZeroUsize inputs"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;

            #[test]
            fn returns_configured_per_worker_verus_threads() {
                let jobs = NonZeroUsize::new(6).expect("6");
                let workers = NonZeroUsize::new(2).expect("2");
                let threads = NonZeroUsize::new(3).expect("3");
                let budget = ParallelBudget::try_new(jobs, 5, workers, threads).expect("valid");
                assert_eq!(budget.verus_threads(), threads);
            }
        }
    }

    mod schedule {
        //! Boundary unit tests for `Schedule::from_jobs`.

        mod from_jobs {
            #![expect(
                clippy::expect_used,
                reason = "constant positive counts construct valid NonZeroUsize inputs"
            )]

            use super::super::super::{ParallelBudget, Schedule};
            use core::num::NonZeroUsize;

            fn nz(value: usize) -> NonZeroUsize {
                NonZeroUsize::new(value).expect("positive")
            }

            #[test]
            fn selects_serial_for_unset_single_job_or_single_mutant() {
                assert_eq!(
                    Schedule::from_jobs(None, 0),
                    Schedule::Serial {
                        verus_threads: None
                    }
                );
                assert_eq!(
                    Schedule::from_jobs(None, 8),
                    Schedule::Serial {
                        verus_threads: None
                    }
                );
                assert_eq!(
                    Schedule::from_jobs(Some(nz(1)), 8),
                    Schedule::Serial {
                        verus_threads: Some(nz(1))
                    }
                );
                assert_eq!(
                    Schedule::from_jobs(Some(nz(4)), 0),
                    Schedule::Serial {
                        verus_threads: Some(nz(4))
                    }
                );
                assert_eq!(
                    Schedule::from_jobs(Some(nz(4)), 1),
                    Schedule::Serial {
                        verus_threads: Some(nz(4))
                    }
                );
            }

            #[test]
            fn bounds_workers_and_total_verus_threads_for_parallel_campaigns() {
                assert_eq!(
                    Schedule::from_jobs(Some(nz(4)), 10),
                    Schedule::Parallel(
                        ParallelBudget::try_new(nz(4), 10, nz(4), nz(1)).expect("v")
                    )
                );
                assert_eq!(
                    Schedule::from_jobs(Some(nz(4)), 2),
                    Schedule::Parallel(ParallelBudget::try_new(nz(4), 2, nz(2), nz(2)).expect("v"))
                );
                assert_eq!(
                    Schedule::from_jobs(Some(nz(8)), 3),
                    Schedule::Parallel(ParallelBudget::try_new(nz(8), 3, nz(3), nz(2)).expect("v"))
                );
            }
        }
    }

    mod worker_child_guard {
        //! Direct lifecycle teardown tests for `impl Drop for WorkerChildGuard`.

        mod drop {
            #![expect(
                clippy::expect_used,
                reason = "spawning and probing a controlled sleep child must succeed"
            )]

            use super::super::super::{ExecutionError, WorkerChildGuard, stop_and_reap_with_poll};
            use core::time::Duration;
            use rustix::io::Errno;
            use rustix::process::{Pid, WaitOptions, test_kill_process, waitpid};
            use std::fs;
            use std::io;
            use std::os::unix::process::CommandExt as _;
            use std::process::Command;
            use std::thread;
            use std::time::Instant;

            #[test]
            fn stops_and_reaps_live_process_group_on_drop() {
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "sleep 30"]).process_group(0);
                let child = cmd.spawn().expect("spawn sleeper");
                let pid = Pid::from_raw(i32::try_from(child.id()).expect("pid fits i32"))
                    .expect("positive pid");
                let mut guard = WorkerChildGuard::new(child, Duration::from_millis(100));
                assert!(
                    !guard
                        .exited_without_reaping()
                        .expect("live child must report not exited")
                );
                drop(guard);
                assert_eq!(test_kill_process(pid), Err(Errno::SRCH));

                // Exiting child must eventually report exited_without_reaping() == Ok(true).
                let mut fast = Command::new("/bin/sh");
                fast.args(["-c", "exit 0"]).process_group(0);
                let mut fast_guard = WorkerChildGuard::new(
                    fast.spawn().expect("spawn fast"),
                    Duration::from_millis(100),
                );
                let fast_wait = Instant::now();
                let mut observed_exit = false;
                while fast_wait.elapsed() < Duration::from_secs(4) {
                    if fast_guard
                        .exited_without_reaping()
                        .expect("poll fast child")
                    {
                        observed_exit = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    observed_exit,
                    "exited child must report exited_without_reaping"
                );
                drop(fast_guard);

                // Child catching SIGTERM must get its grace window before SIGKILL.
                let dir = tempfile::tempdir().expect("tempdir");
                let ready = dir.path().join("ready");
                let cleaned = dir.path().join("cleaned");
                let mut graceful = Command::new("/bin/sh");
                graceful
                    .args([
                        "-c",
                        "trap 'sleep 0.08; printf cleaned > \"$2\"; exit 0' TERM; sleep 30 & : > \"$1\"; wait",
                        "_",
                    ])
                    .arg(&ready)
                    .arg(&cleaned)
                    .process_group(0);
                let graceful_child = graceful.spawn().expect("spawn graceful sleeper");
                let graceful_pid =
                    Pid::from_raw(i32::try_from(graceful_child.id()).expect("pid fits i32"))
                        .expect("positive pid");
                let graceful_guard =
                    WorkerChildGuard::new(graceful_child, Duration::from_millis(600));
                let wait_start = Instant::now();
                while !ready.exists() && wait_start.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(ready.exists(), "graceful child armed SIGTERM trap");
                drop(graceful_guard);
                assert_eq!(test_kill_process(graceful_pid), Err(Errno::SRCH));
                assert_eq!(
                    fs::read(&cleaned).expect("graceful cleanup marker written during grace"),
                    b"cleaned"
                );

                // TERM-ignoring child must wait out the grace window then escalate to SIGKILL.
                let ignore_ready = dir.path().join("ignore-ready");
                let mut ignore_term = Command::new("/bin/sh");
                ignore_term
                    .args(["-c", "trap '' TERM; : > \"$1\"; sleep 30", "_"])
                    .arg(&ignore_ready)
                    .process_group(0);
                let stub = ignore_term.spawn().expect("spawn TERM-ignoring sleeper");
                let stub_pid = Pid::from_raw(i32::try_from(stub.id()).expect("pid fits i32"))
                    .expect("positive pid");
                let grace = Duration::from_millis(120);
                let stub_guard = WorkerChildGuard::new(stub, grace);
                let wait_ignore = Instant::now();
                while !ignore_ready.exists() && wait_ignore.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(ignore_ready.exists(), "TERM-ignoring child armed trap");
                let drop_started = Instant::now();
                drop(stub_guard);
                assert!(
                    drop_started.elapsed() >= grace,
                    "TERM-ignoring child must wait out the grace window before SIGKILL",
                );
                assert_eq!(test_kill_process(stub_pid), Err(Errno::SRCH));
            }

            #[test]
            fn escalates_to_sigkill_on_entry_and_mid_grace_poll_errors() {
                use std::env;
                use std::process::Stdio;

                const LEADER_PROBE: &str = "execution::parallel::test_support::assert_leader_forwards_sigterm_to_isolated_descendant";

                let dir = tempfile::tempdir().expect("tempdir");

                // Entry and mid-grace non-ECHILD poll errors must preserve the grace window so
                // an owned leader can forward SIGTERM to an independently grouped descendant.
                for entry_err in [true, false] {
                    let tag = if entry_err { "entry" } else { "mid" };
                    let ready = dir.path().join(format!("{tag}-ready"));
                    let desc_file = dir.path().join(format!("{tag}-desc.pid"));
                    let forwarded = dir.path().join(format!("{tag}-forwarded"));
                    let mut leader = Command::new(env::current_exe().expect("test binary"))
                        .args(["--exact", LEADER_PROBE, "--ignored"])
                        .env("RTI_TEST_READY_FILE", &ready)
                        .env("RTI_TEST_DESC_PID_FILE", &desc_file)
                        .env("RTI_TEST_FORWARDED_FILE", &forwarded)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .process_group(0)
                        .spawn()
                        .expect("spawn leader probe");
                    let wait = Instant::now();
                    while (!ready.exists() || !desc_file.exists())
                        && wait.elapsed() < Duration::from_secs(4)
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    assert!(ready.exists() && desc_file.exists());
                    let mut first = true;
                    let status =
                        stop_and_reap_with_poll(&mut leader, Duration::from_millis(450), |_| {
                            if !entry_err && first {
                                first = false;
                                Ok(false)
                            } else {
                                Err(ExecutionError::Io(io::Error::other("poll failed")))
                            }
                        })
                        .expect("non-ECHILD poll error must still reap");
                    assert!(
                        status.success(),
                        "leader must exit cleanly after forwarding"
                    );
                    assert_eq!(fs::read(&forwarded).expect("forwarded"), b"forwarded");
                    let desc_pid = Pid::from_raw(
                        fs::read_to_string(&desc_file)
                            .expect("desc pid")
                            .trim()
                            .parse::<i32>()
                            .expect("valid desc pid"),
                    )
                    .expect("positive desc pid");
                    assert_eq!(test_kill_process(desc_pid), Err(Errno::SRCH));
                }

                // TERM-ignoring child waits out the grace window on non-ECHILD poll error then SIGKILLs.
                let ready = dir.path().join("poll-err-ready");
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "trap '' TERM; : > \"$1\"; sleep 30", "_"])
                    .arg(&ready)
                    .process_group(0);
                let mut child = cmd.spawn().expect("spawn TERM-ignoring child");
                let pid = Pid::from_raw(i32::try_from(child.id()).expect("pid fits i32"))
                    .expect("positive pid");
                let wait_start = Instant::now();
                while !ready.exists() && wait_start.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(ready.exists(), "poll-error child armed trap");
                let grace = Duration::from_millis(120);
                let started = Instant::now();
                let _status = stop_and_reap_with_poll(&mut child, grace, |_| {
                    Err(ExecutionError::Io(io::Error::other("poll failed")))
                })
                .expect("non-ECHILD poll error must escalate to SIGKILL after grace");
                assert!(
                    started.elapsed() >= grace,
                    "non-ECHILD poll error must preserve grace window before SIGKILL",
                );
                assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
            }

            #[test]
            fn skips_signaling_on_entry_and_mid_grace_echild() {
                const EXIT_OK: i32 = 0;

                let dir = tempfile::tempdir().expect("tempdir");

                // Entry ECHILD in stop_and_reap_with_poll sends NEITHER SIGTERM NOR SIGKILL.
                let echild_ready = dir.path().join("echild-ready");
                let echild_marker = dir.path().join("echild-term");
                let mut echild_cmd = Command::new("/bin/sh");
                echild_cmd
                    .args([
                        "-c",
                        "trap 'printf term > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.12",
                        "_",
                    ])
                    .arg(&echild_ready)
                    .arg(&echild_marker)
                    .process_group(0);
                let mut echild_child = echild_cmd.spawn().expect("spawn echild fixture");
                let wait_echild = Instant::now();
                while !echild_ready.exists() && wait_echild.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(echild_ready.exists(), "echild fixture armed trap");
                let err =
                    stop_and_reap_with_poll(&mut echild_child, Duration::from_secs(5), |_| {
                        Err(ExecutionError::Io(io::Error::from_raw_os_error(
                            Errno::CHILD.raw_os_error(),
                        )))
                    })
                    .expect_err("entry ECHILD must propagate without signaling");
                assert!(matches!(
                    &err,
                    ExecutionError::Io(io_err)
                        if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                ));
                let status = echild_child
                    .wait()
                    .expect("reap un-signaled echild fixture");
                assert_eq!(status.code(), Some(EXIT_OK));
                assert!(
                    !echild_marker.exists(),
                    "entry ECHILD must not send SIGTERM"
                );

                // Mid-grace ECHILD sends SIGTERM then returns without sending SIGKILL.
                let mid_ready = dir.path().join("mid-echild-ready");
                let mid_marker = dir.path().join("mid-echild-term");
                let mut mid_cmd = Command::new("/bin/sh");
                mid_cmd
                    .args([
                        "-c",
                        "trap 'sleep 0.05; printf term > \"$2\"; exit 0' TERM; sleep 30 & : > \"$1\"; wait",
                        "_",
                    ])
                    .arg(&mid_ready)
                    .arg(&mid_marker)
                    .process_group(0);
                let mut mid_child = mid_cmd.spawn().expect("spawn mid-grace echild fixture");
                let wait_mid = Instant::now();
                while !mid_ready.exists() && wait_mid.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(mid_ready.exists(), "mid-grace echild fixture armed trap");
                let mut first_mid = true;
                let mid_started = Instant::now();
                let mid_err =
                    stop_and_reap_with_poll(&mut mid_child, Duration::from_secs(5), |_| {
                        if first_mid {
                            first_mid = false;
                            Ok(false)
                        } else {
                            Err(ExecutionError::Io(io::Error::from_raw_os_error(
                                Errno::CHILD.raw_os_error(),
                            )))
                        }
                    })
                    .expect_err("mid-grace ECHILD must propagate without SIGKILL");
                assert!(
                    mid_started.elapsed() < Duration::from_secs(2),
                    "mid-grace ECHILD must return immediately instead of waiting out grace",
                );
                assert!(matches!(
                    &mid_err,
                    ExecutionError::Io(io_err)
                        if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                ));
                let mid_status = mid_child.wait().expect("reap mid-grace echild fixture");
                assert_eq!(mid_status.code(), Some(EXIT_OK));
                assert_eq!(
                    fs::read(&mid_marker).expect("SIGTERM reached child"),
                    b"term"
                );
            }

            #[test]
            fn skips_sigkill_on_grace_end_echild() {
                const EXIT_OK: i32 = 0;

                let dir = tempfile::tempdir().expect("tempdir");
                let end_ready = dir.path().join("end-ready");
                let mut end_cmd = Command::new("/bin/sh");
                end_cmd
                    .args(["-c", "trap '' TERM; : > \"$1\"; sleep 0.12", "_"])
                    .arg(&end_ready)
                    .process_group(0);
                let mut end_child = end_cmd.spawn().expect("spawn grace-end echild fixture");
                let wait_end = Instant::now();
                while !end_ready.exists() && wait_end.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(end_ready.exists());
                let grace = Duration::from_millis(40);
                let grace_started = Instant::now();
                let end_err = stop_and_reap_with_poll(&mut end_child, grace, |_| {
                    if grace_started.elapsed() < grace {
                        Ok(false)
                    } else {
                        Err(ExecutionError::Io(io::Error::from_raw_os_error(
                            Errno::CHILD.raw_os_error(),
                        )))
                    }
                })
                .expect_err("grace-end ECHILD must skip SIGKILL");
                assert!(matches!(
                    &end_err,
                    ExecutionError::Io(io_err)
                        if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                ));
                let end_status = end_child.wait().expect("reap un-SIGKILLed child");
                assert_eq!(end_status.code(), Some(EXIT_OK));
            }

            #[test]
            fn disarms_worker_child_guard_on_echild() {
                const EXIT_OK: i32 = 0;

                let dir = tempfile::tempdir().expect("tempdir");
                let guard_ready = dir.path().join("guard-ready");
                let guard_marker = dir.path().join("guard-term");
                let mut guard_cmd = Command::new("/bin/sh");
                guard_cmd
                    .args([
                        "-c",
                        "trap 'printf term > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.12",
                        "_",
                    ])
                    .arg(&guard_ready)
                    .arg(&guard_marker)
                    .process_group(0);
                let guard_child = guard_cmd.spawn().expect("spawn guard echild fixture");
                let guard_pid =
                    Pid::from_raw(i32::try_from(guard_child.id()).expect("pid fits i32"))
                        .expect("positive pid");
                let mut guard = WorkerChildGuard::new(guard_child, Duration::from_millis(200));
                let wait_guard = Instant::now();
                while !guard_ready.exists() && wait_guard.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(guard_ready.exists(), "guard echild fixture armed trap");
                let guard_err = guard
                    .exited_without_reaping_with_poll(|_| {
                        Err(ExecutionError::Io(io::Error::from_raw_os_error(
                            Errno::CHILD.raw_os_error(),
                        )))
                    })
                    .expect_err("ECHILD must propagate from guard");
                assert!(matches!(
                    &guard_err,
                    ExecutionError::Io(io_err)
                        if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                ));
                assert!(guard.child.is_none(), "ECHILD must disarm WorkerChildGuard");
                assert!(
                    guard
                        .exited_without_reaping()
                        .expect("disarmed guard reports exited"),
                );
                drop(guard);
                let (_reaped_pid, wait_status) = waitpid(Some(guard_pid), WaitOptions::empty())
                    .expect("reap disarmed test child")
                    .expect("child exited cleanly");
                assert_eq!(wait_status.exit_status(), Some(EXIT_OK));
                assert!(
                    !guard_marker.exists(),
                    "disarmed Drop must not send SIGTERM"
                );
            }
        }
    }

    mod cancel_on_drop {
        //! Direct RAII cancellation latch tests for `impl Drop for CancelOnDrop`.

        mod drop {
            #![expect(
                clippy::expect_used,
                reason = "controlled panic simulation exercises drop-on-unwind"
            )]

            use super::super::super::CancelOnDrop;
            use core::sync::atomic::{AtomicBool, Ordering};
            use std::thread;

            #[test]
            fn latches_flag_when_armed_or_panicking_and_leaves_clear_when_disarmed() {
                let armed_flag = AtomicBool::new(false);
                {
                    let _guard = CancelOnDrop::new(&armed_flag);
                }
                assert!(armed_flag.load(Ordering::Acquire));

                let disarmed_flag = AtomicBool::new(false);
                let mut guard = CancelOnDrop::new(&disarmed_flag);
                guard.disarm();
                drop(guard);
                assert!(!disarmed_flag.load(Ordering::Acquire));

                let panic_flag = AtomicBool::new(false);
                let panicked = thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            let _guard = CancelOnDrop::new(&panic_flag);
                            let empty: [u8; 0] = [];
                            let _boom = empty.first().expect("simulated worker panic");
                        })
                        .join()
                });
                assert!(panicked.is_err());
                assert!(panic_flag.load(Ordering::Acquire));
            }
        }
    }

    mod parallel_plan {
        //! Plan persistence and validation round-trips for `ParallelPlan::write`.

        mod write {
            #![expect(
                clippy::expect_used,
                reason = "valid parallel budgets and temp directories must succeed"
            )]

            use super::super::super::{ExecutionError, ParallelBudget, ParallelPlan};
            use core::num::NonZeroUsize;

            #[test]
            fn persists_valid_plan_and_rejects_mismatched_selection_or_missing_dir() {
                let dir = tempfile::tempdir().expect("plan tempdir");
                let jobs = NonZeroUsize::new(4).expect("4");
                let workers = NonZeroUsize::new(2).expect("2");
                let threads = NonZeroUsize::new(2).expect("2");
                let budget = ParallelBudget::try_new(jobs, 3, workers, threads).expect("budget");
                let target = dir.path().join("target");
                ParallelPlan::write(dir.path(), budget, 3, target.clone()).expect("write plan");
                let loaded = ParallelPlan::load(dir.path(), 3).expect("load written plan");
                assert_eq!(loaded.budget, budget);
                assert_eq!(loaded.target, target);
                assert!(matches!(
                    ParallelPlan::write(dir.path(), budget, 1, target.clone()),
                    Err(ExecutionError::InvalidParallelPlan)
                ));
                assert!(matches!(
                    ParallelPlan::write(&dir.path().join("missing-dir"), budget, 3, target),
                    Err(ExecutionError::Io(_))
                ));
            }
        }
    }

    mod compatibility_fallback {
        //! Deterministic fallback detection for external path deps, ancestor configs, Dylint, metadata failure, and SHA-256.

        #[test]
        fn detects_all_serial_fallback_conditions_and_accepts_clean_workspace() {
            super::super::test_support::compatibility_fallback_cases();
        }
    }

    mod parallel_coordinator {
        //! End-to-end isolated worker execution, soundness regressions, and error boundaries.

        #[test]
        fn merges_isolated_workers_deterministically_for_proof_survived_and_mixed_batches() {
            super::super::test_support::coordinator_scenarios();
        }

        #[test]
        fn rejects_invalid_plan_contamination_exit_mismatch_timeout_and_bad_lifecycle() {
            super::super::test_support::coordinator_error_and_isolation_cases();
        }

        #[test]
        fn prevents_worker_clone_env_false_kills_lock_collisions_and_baked_manifest_paths() {
            super::super::test_support::real_cargo_soundness_regressions();
        }

        #[test]
        #[expect(
            clippy::expect_used,
            reason = "supervise_worker teardown fixture setup must succeed"
        )]
        fn stops_and_reaps_worker_before_returning_poll_error() {
            use super::super::{
                ExecutionError, GitTreeId, Journal, WorkerChildGuard, WorkerSupervisor,
                supervise_worker_with_poll,
            };
            use core::sync::atomic::AtomicBool;
            use core::time::Duration;
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::io;
            use std::os::unix::net::UnixListener;
            use std::os::unix::process::CommandExt as _;
            use std::process::Command;

            let dir = tempfile::Builder::new()
                .prefix("rti-sup-")
                .tempdir_in("/tmp")
                .expect("short tempdir for unix socket");
            let listener = UnixListener::bind(dir.path().join("hook")).expect("bind socket");
            listener.set_nonblocking(true).expect("nonblocking socket");
            let tree = GitTreeId::try_new("0".repeat(40)).expect("tree id");
            let journal = Journal::create(dir.path(), &tree).expect("journal");
            let mut supervisor =
                WorkerSupervisor::new(0, dir.path(), &[], &journal).expect("empty supervisor");
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "sleep 30"]).process_group(0);
            let spawned = cmd.spawn().expect("spawn live worker");
            let pid = Pid::from_raw(i32::try_from(spawned.id()).expect("pid fits i32"))
                .expect("positive pid");
            let mut guard = WorkerChildGuard::new(spawned, Duration::from_millis(100));
            let global_cancel = AtomicBool::new(false);
            let local_cancel = AtomicBool::new(false);
            let err = supervise_worker_with_poll(
                &mut supervisor,
                &listener,
                &mut guard,
                &global_cancel,
                &local_cancel,
                |_| Err(ExecutionError::Io(io::Error::other("poll failed"))),
            )
            .expect_err("injected poll error must fail supervise_worker");
            assert!(matches!(
                &err,
                ExecutionError::Io(io_err) if io_err.to_string() == "poll failed"
            ));
            // Worker must already be stopped and reaped BEFORE guard is dropped (so failure log copy cannot race it).
            assert!(guard.child.is_none());
            assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
        }

        #[test]
        #[expect(
            clippy::expect_used,
            reason = "supervise_worker lifecycle error fixture setup must succeed"
        )]
        fn tears_down_worker_on_cancel_active_serve_and_post_exit_serve_errors() {
            use super::super::{
                ExecutionError, GitTreeId, Journal, WorkerChildGuard, WorkerSupervisor,
                supervise_worker_with_poll,
            };
            use core::sync::atomic::AtomicBool;
            use core::time::Duration;
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::io::Write as _;
            use std::net::Shutdown;
            use std::os::unix::net::{UnixListener, UnixStream};
            use std::os::unix::process::CommandExt as _;
            use std::process::Command;

            let dir = tempfile::Builder::new()
                .prefix("rti-sup-")
                .tempdir_in("/tmp")
                .expect("short tempdir for unix socket");
            let sock_path = dir.path().join("hook");
            let listener = UnixListener::bind(&sock_path).expect("bind socket");
            listener.set_nonblocking(true).expect("nonblocking socket");
            let tree = GitTreeId::try_new("0".repeat(40)).expect("tree id");
            let journal = Journal::create(dir.path(), &tree).expect("journal");
            let mut supervisor =
                WorkerSupervisor::new(0, dir.path(), &[], &journal).expect("empty supervisor");

            // 1. Cancellation stops and reaps worker immediately.
            let mut cancel_cmd = Command::new("/bin/sh");
            cancel_cmd.args(["-c", "sleep 30"]).process_group(0);
            let cancel_child = cancel_cmd.spawn().expect("spawn cancel worker");
            let cancel_pid = Pid::from_raw(i32::try_from(cancel_child.id()).expect("pid"))
                .expect("positive pid");
            let mut cancel_guard = WorkerChildGuard::new(cancel_child, Duration::from_millis(80));
            let cancel_err = supervise_worker_with_poll(
                &mut supervisor,
                &listener,
                &mut cancel_guard,
                &AtomicBool::new(false),
                &AtomicBool::new(true),
                |_| Ok(false),
            )
            .expect_err("cancellation must fail");
            assert!(matches!(cancel_err, ExecutionError::ParallelCancelled));
            assert!(cancel_guard.child.is_none());
            assert_eq!(test_kill_process(cancel_pid), Err(Errno::SRCH));

            // 2. Active-loop malformed lifecycle request stops and reaps worker before returning error.
            let mut active_stream = UnixStream::connect(&sock_path).expect("connect active");
            active_stream
                .write_all(b"not-json")
                .expect("write malformed");
            active_stream
                .shutdown(Shutdown::Write)
                .expect("shutdown write");
            let mut active_cmd = Command::new("/bin/sh");
            active_cmd.args(["-c", "sleep 30"]).process_group(0);
            let active_child = active_cmd.spawn().expect("spawn active worker");
            let active_pid = Pid::from_raw(i32::try_from(active_child.id()).expect("pid"))
                .expect("positive pid");
            let mut active_guard = WorkerChildGuard::new(active_child, Duration::from_millis(80));
            let active_err = supervise_worker_with_poll(
                &mut supervisor,
                &listener,
                &mut active_guard,
                &AtomicBool::new(false),
                &AtomicBool::new(false),
                |_| Ok(false),
            )
            .expect_err("active serve error must fail");
            assert!(matches!(active_err, ExecutionError::Json(_)));
            assert!(active_guard.child.is_none());
            assert_eq!(test_kill_process(active_pid), Err(Errno::SRCH));

            // 3. Post-exit queued malformed lifecycle request finishes reaping worker before returning error.
            let mut post_cmd = Command::new("/bin/sh");
            post_cmd.args(["-c", "sleep 30"]).process_group(0);
            let post_child = post_cmd.spawn().expect("spawn post-exit worker");
            let post_pid =
                Pid::from_raw(i32::try_from(post_child.id()).expect("pid")).expect("positive pid");
            let mut post_guard = WorkerChildGuard::new(post_child, Duration::from_millis(80));
            let mut held_post_stream = None;
            let post_err = supervise_worker_with_poll(
                &mut supervisor,
                &listener,
                &mut post_guard,
                &AtomicBool::new(false),
                &AtomicBool::new(false),
                |_| {
                    let mut post_stream = UnixStream::connect(&sock_path).expect("connect post");
                    post_stream
                        .write_all(b"not-json")
                        .expect("write post malformed");
                    post_stream
                        .shutdown(Shutdown::Write)
                        .expect("shutdown post write");
                    held_post_stream = Some(post_stream);
                    Ok(true)
                },
            )
            .expect_err("post-exit serve error must fail");
            drop(held_post_stream);
            assert!(matches!(post_err, ExecutionError::Json(_)));
            assert!(post_guard.child.is_none());
            assert_eq!(test_kill_process(post_pid), Err(Errno::SRCH));
        }

        #[test]
        #[expect(
            clippy::expect_used,
            reason = "post-exit valid lifecycle fixture setup must succeed"
        )]
        fn drains_valid_post_exit_lifecycle_message_before_reaping() {
            use super::super::{
                Challenge, GitTreeId, Journal, WorkerChildGuard, WorkerSupervisor,
                supervise_worker_with_poll,
            };
            use crate::checkout::LifecyclePhase;
            use crate::mutation::{Candidate, MutantId, MutationCampaign};
            use crate::selection::TestPrefix;
            use crate::workspace::{PackageName, SourcePath, TargetKind, TargetName};
            use crate::{EditSpan, SourceSubstitution};
            use core::sync::atomic::AtomicBool;
            use core::time::Duration;
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::fs;
            use std::io::{Read as _, Write as _};
            use std::net::Shutdown;
            use std::os::unix::net::{UnixListener, UnixStream};
            use std::os::unix::process::CommandExt as _;
            use std::process::Command;
            use std::sync::Arc;

            let dir = tempfile::Builder::new()
                .prefix("rti-post-")
                .tempdir_in("/tmp")
                .expect("short tempdir for unix socket");
            let sock_path = dir.path().join("hook");
            let listener = UnixListener::bind(&sock_path).expect("bind socket");
            listener.set_nonblocking(true).expect("nonblocking socket");
            fs::write(dir.path().join("a.rs"), b"pub fn f() -> u8 { 1 }\n").expect("write a.rs");
            let id = MutantId::try_new(String::from("m1")).expect("mutant id");
            let challenge = Challenge {
                candidate: Candidate {
                    id: id.clone(),
                    campaign: MutationCampaign::Rust,
                    package: PackageName::try_new(String::from("demo")).expect("pkg"),
                    file: SourcePath::try_new(String::from("a.rs")).expect("path"),
                    function: Some(String::from("f")),
                    substitution: Arc::new(
                        SourceSubstitution::try_new(
                            EditSpan::try_new(19, 20).expect("span"),
                            String::from("1"),
                            String::from("2"),
                        )
                        .expect("substitution"),
                    ),
                },
                external_property: None,
                external_unit: None,
                target_kind: TargetKind::Lib,
                target_name: TargetName::try_new(String::from("demo")).expect("target"),
                unit_prefixes: vec![TestPrefix::try_new(String::from("tests::f::")).expect("u")],
                property_prefixes: vec![
                    TestPrefix::try_new(String::from("proptests::f::")).expect("p"),
                ],
                verus_verified: false,
            };
            let tree = GitTreeId::try_new("0".repeat(40)).expect("tree id");
            let journal = Journal::create(dir.path(), &tree).expect("journal");
            let mut supervisor =
                WorkerSupervisor::new(0, dir.path(), &[challenge], &journal).expect("supervisor");
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "exit 0"]).process_group(0);
            let child = cmd.spawn().expect("spawn worker");
            let pid = Pid::from_raw(i32::try_from(child.id()).expect("pid")).expect("positive pid");
            let mut guard = WorkerChildGuard::new(child, Duration::from_millis(80));
            let mut held_stream = None;
            let payload = serde_json::to_vec(&(LifecyclePhase::Prepare, &id)).expect("json");
            let status = supervise_worker_with_poll(
                &mut supervisor,
                &listener,
                &mut guard,
                &AtomicBool::new(false),
                &AtomicBool::new(false),
                |_| {
                    let mut stream = UnixStream::connect(&sock_path).expect("connect post-exit");
                    stream.write_all(&payload).expect("write prepare");
                    stream.shutdown(Shutdown::Write).expect("shutdown write");
                    held_stream = Some(stream);
                    Ok(true)
                },
            )
            .expect("valid post-exit lifecycle message must drain cleanly");
            let mut reply = Vec::new();
            let _read = held_stream
                .expect("stream opened")
                .read_to_end(&mut reply)
                .expect("read ok reply");
            assert_eq!(reply, b"ok");
            assert!(status.success() || status.code().is_none());
            assert!(guard.child.is_none());
            assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
        }
    }
}

#[cfg(test)]
mod proptests {
    //! Universal scheduling and parallel coordinator invariants.

    mod parallel_budget {
        //! Property checks for `ParallelBudget` constructors and accessors.

        mod try_new {
            #![expect(
                clippy::expect_used,
                reason = "proptest ranges guarantee positive job, worker, and thread counts"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const ONE: usize = 1;
            const MAX_DIM: usize = 32;

            proptest! {
                #![proptest_config(Config::with_cases(64))]

                #[test]
                fn accepts_exactly_valid_budgets(
                    jobs_raw in ONE..=MAX_DIM,
                    selected in 0..=MAX_DIM,
                    workers_raw in ONE..=MAX_DIM,
                    threads_raw in ONE..=MAX_DIM,
                ) {
                    let jobs = NonZeroUsize::new(jobs_raw).expect("jobs");
                    let workers = NonZeroUsize::new(workers_raw).expect("workers");
                    let threads = NonZeroUsize::new(threads_raw).expect("threads");
                    let expected_ok = workers_raw >= 2
                        && workers_raw <= selected
                        && workers_raw
                            .checked_mul(threads_raw)
                            .is_some_and(|total| total <= jobs_raw);
                    let built = ParallelBudget::try_new(jobs, selected, workers, threads);
                    prop_assert_eq!(built.is_some(), expected_ok);
                    if let Some(budget) = built {
                        prop_assert_eq!(budget.jobs(), jobs);
                        prop_assert_eq!(budget.workers(), workers);
                        prop_assert_eq!(budget.verus_threads(), threads);
                    }
                }
            }
        }

        mod jobs {
            #![expect(
                clippy::expect_used,
                reason = "proptest range guarantees positive counts"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const MIN_W: usize = 2;
            const MAX_W: usize = 16;

            proptest! {
                #![proptest_config(Config::with_cases(32))]

                #[test]
                fn returns_exact_total_jobs(workers_raw in MIN_W..=MAX_W, extra in 0..=MAX_W) {
                    let jobs_raw = workers_raw.checked_add(extra).expect("bounded");
                    let jobs = NonZeroUsize::new(jobs_raw).expect("jobs");
                    let workers = NonZeroUsize::new(workers_raw).expect("workers");
                    let budget =
                        ParallelBudget::try_new(jobs, workers_raw, workers, NonZeroUsize::MIN)
                            .expect("valid");
                    prop_assert_eq!(budget.jobs(), jobs);
                }
            }
        }

        mod workers {
            #![expect(
                clippy::expect_used,
                reason = "proptest range guarantees positive counts"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const MIN_W: usize = 2;
            const MAX_W: usize = 16;

            proptest! {
                #![proptest_config(Config::with_cases(32))]

                #[test]
                fn returns_exact_workers(workers_raw in MIN_W..=MAX_W, extra in 0..=MAX_W) {
                    let jobs = NonZeroUsize::new(workers_raw.checked_add(extra).expect("bounded"))
                        .expect("jobs");
                    let workers = NonZeroUsize::new(workers_raw).expect("workers");
                    let budget =
                        ParallelBudget::try_new(jobs, workers_raw, workers, NonZeroUsize::MIN)
                            .expect("valid");
                    prop_assert_eq!(budget.workers(), workers);
                }
            }
        }

        mod verus_threads {
            #![expect(
                clippy::expect_used,
                reason = "proptest range guarantees positive counts"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const MIN_W: usize = 2;
            const MAX_W: usize = 8;
            const MIN_T: usize = 1;
            const MAX_T: usize = 8;

            proptest! {
                #![proptest_config(Config::with_cases(32))]

                #[test]
                fn returns_exact_verus_threads(
                    workers_raw in MIN_W..=MAX_W,
                    threads_raw in MIN_T..=MAX_T,
                ) {
                    let jobs_raw = workers_raw.checked_mul(threads_raw).expect("bounded");
                    let jobs = NonZeroUsize::new(jobs_raw).expect("jobs");
                    let workers = NonZeroUsize::new(workers_raw).expect("workers");
                    let threads = NonZeroUsize::new(threads_raw).expect("threads");
                    let budget =
                        ParallelBudget::try_new(jobs, workers_raw, workers, threads).expect("valid");
                    prop_assert_eq!(budget.verus_threads(), threads);
                }
            }
        }
    }

    mod schedule {
        //! Property checks for `Schedule::from_jobs`.

        mod from_jobs {
            #![expect(
                clippy::expect_used,
                reason = "proptest range guarantees positive job counts"
            )]

            use super::super::super::{ParallelBudget, Schedule};
            use core::num::NonZeroUsize;
            use proptest::option;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const MIN_JOBS: usize = 1;
            const MAX_JOBS: usize = 64;
            const ZERO: usize = 0;

            proptest! {
                #![proptest_config(Config::with_cases(64))]

                #[test]
                fn preserves_serial_fallback_and_total_z3_concurrency_bound(
                    jobs_opt in option::of(MIN_JOBS..=MAX_JOBS),
                    selected_count in ZERO..=MAX_JOBS,
                ) {
                    let jobs = jobs_opt.map(|n| NonZeroUsize::new(n).expect("positive jobs"));
                    let plan = Schedule::from_jobs(jobs, selected_count);
                    match jobs {
                        None => {
                            prop_assert_eq!(plan, Schedule::Serial { verus_threads: None });
                        }
                        Some(limit) if limit.get() <= 1 || selected_count <= 1 => {
                            prop_assert_eq!(
                                plan,
                                Schedule::Serial {
                                    verus_threads: Some(limit),
                                }
                            );
                        }
                        Some(limit) => {
                            let expected_workers = limit.get().min(selected_count);
                            let expected_threads = limit
                                .get()
                                .checked_div(expected_workers)
                                .expect("workers >= 2");
                            let expected = ParallelBudget::try_new(
                                limit,
                                selected_count,
                                NonZeroUsize::new(expected_workers).expect("positive workers"),
                                NonZeroUsize::new(expected_threads).expect("positive threads"),
                            )
                            .expect("valid schedule budget");
                            prop_assert_eq!(plan, Schedule::Parallel(expected));
                            if let Schedule::Parallel(budget) = plan {
                                prop_assert_eq!(budget.jobs(), limit);
                                prop_assert!(budget.workers().get() >= 2);
                                prop_assert!(budget.workers().get() <= limit.get());
                                prop_assert!(budget.workers().get() <= selected_count);
                                prop_assert!(budget.verus_threads().get() >= 1);
                                prop_assert!(
                                    budget
                                        .workers()
                                        .get()
                                        .checked_mul(budget.verus_threads().get())
                                        .is_some_and(|total| total <= limit.get())
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod worker_child_guard {
        //! Property checks for `impl Drop for WorkerChildGuard`.

        mod drop {
            #![expect(
                clippy::expect_used,
                reason = "spawning and probing generated sleep intervals must succeed"
            )]

            use super::super::super::{ExecutionError, WorkerChildGuard, stop_and_reap_with_poll};
            use core::time::Duration;
            use proptest::prelude::*;
            use rustix::io::Errno;
            use rustix::process::{Pid, WaitOptions, test_kill_process, waitpid};
            use std::env;
            use std::fs;
            use std::io;
            use std::os::unix::process::CommandExt as _;
            use std::process::{Command, Stdio};
            use std::thread;
            use std::time::Instant;

            const MIN_MS: u64 = 1_500;
            const MAX_MS: u64 = 2_000;
            const MIN_IGNORE_MS: u64 = 80;
            const MAX_IGNORE_MS: u64 = 160;

            proptest! {
                #![proptest_config(super::super::super::test_support::cases(3))]

                #[test]
                fn reaps_child_across_generated_grace_windows(
                    grace_ms in MIN_MS..=MAX_MS,
                    ignore_ms in MIN_IGNORE_MS..=MAX_IGNORE_MS,
                    token in "[a-z0-9]{2,8}",
                ) {
                    const EXIT_OK: i32 = 0;

                    let dir = tempfile::tempdir().expect("tempdir");
                    let ready = dir.path().join("ready");
                    let cleaned = dir.path().join("cleaned");
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args([
                        "-c",
                        "trap 'sleep 0.08; printf \"%s\" \"$3\" > \"$2\"; exit 0' TERM; sleep 30 & : > \"$1\"; wait",
                        "_",
                    ])
                    .arg(&ready)
                    .arg(&cleaned)
                    .arg(&token)
                    .process_group(0);
                    let child = cmd.spawn().expect("spawn graceful sleeper");
                    let pid = Pid::from_raw(i32::try_from(child.id()).expect("pid fits i32"))
                        .expect("positive pid");
                    let mut guard = WorkerChildGuard::new(child, Duration::from_millis(grace_ms));
                    let wait_start = Instant::now();
                    while !ready.exists() && wait_start.elapsed() < Duration::from_secs(4) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    prop_assert!(ready.exists());
                    prop_assert!(!guard.exited_without_reaping().expect("live child not exited"));
                    drop(guard);
                    prop_assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
                    prop_assert_eq!(fs::read(&cleaned).ok(), Some(token.into_bytes()));

                    let mut fast = Command::new("/bin/sh");
                    fast.args(["-c", "exit 0"]).process_group(0);
                    let mut fast_guard = WorkerChildGuard::new(
                        fast.spawn().expect("spawn fast"),
                        Duration::from_millis(100),
                    );
                    let fast_wait = Instant::now();
                    let mut observed_exit = false;
                    while fast_wait.elapsed() < Duration::from_secs(4) {
                        if fast_guard.exited_without_reaping().expect("poll fast") {
                            observed_exit = true;
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    drop(fast_guard);
                    prop_assert!(observed_exit);

                    // TERM-ignoring child waits out grace window then escalates to SIGKILL.
                    let ignore_ready = dir.path().join("ignore-ready");
                    let mut ignore_cmd = Command::new("/bin/sh");
                    ignore_cmd
                        .args(["-c", "trap '' TERM; : > \"$1\"; sleep 30", "_"])
                        .arg(&ignore_ready)
                        .process_group(0);
                    let ignore_child = ignore_cmd.spawn().expect("spawn TERM-ignoring sleeper");
                    let ignore_pid =
                        Pid::from_raw(i32::try_from(ignore_child.id()).expect("pid fits i32"))
                            .expect("positive pid");
                    let ignore_grace = Duration::from_millis(ignore_ms);
                    let ignore_guard = WorkerChildGuard::new(ignore_child, ignore_grace);
                    let wait_ignore = Instant::now();
                    while !ignore_ready.exists() && wait_ignore.elapsed() < Duration::from_secs(4) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    prop_assert!(ignore_ready.exists());
                    let ignore_drop_started = Instant::now();
                    drop(ignore_guard);
                    prop_assert!(ignore_drop_started.elapsed() >= ignore_grace);
                    prop_assert_eq!(test_kill_process(ignore_pid), Err(Errno::SRCH));

                    // Non-ECHILD poll error preserves grace for isolated descendant forwarding and
                    // escalates to SIGKILL after grace expires.
                    let poll_ready = dir.path().join("poll-ready");
                    let mut poll_cmd = Command::new("/bin/sh");
                    poll_cmd
                        .args(["-c", "trap '' TERM; : > \"$1\"; sleep 30", "_"])
                        .arg(&poll_ready)
                        .process_group(0);
                    let mut poll_child = poll_cmd.spawn().expect("spawn poll-error sleeper");
                    let poll_pid =
                        Pid::from_raw(i32::try_from(poll_child.id()).expect("pid fits i32"))
                            .expect("positive pid");
                    let wait_poll = Instant::now();
                    while !poll_ready.exists() && wait_poll.elapsed() < Duration::from_secs(4) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    let poll_grace = Duration::from_millis(ignore_ms);
                    let poll_started = Instant::now();
                    let _reaped = stop_and_reap_with_poll(
                        &mut poll_child,
                        poll_grace,
                        |_| Err(ExecutionError::Io(io::Error::other("poll"))),
                    )
                    .expect("non-ECHILD poll error must reap after grace");
                    prop_assert!(poll_ready.exists());
                    prop_assert!(poll_started.elapsed() >= poll_grace);
                    prop_assert_eq!(test_kill_process(poll_pid), Err(Errno::SRCH));

                    // Isolated-descendant leader receives SIGTERM and cleans up during grace on poll error.
                    let leader_ready = dir.path().join("leader-ready");
                    let desc_file = dir.path().join("desc.pid");
                    let forwarded = dir.path().join("forwarded");
                    let mut leader = Command::new(env::current_exe().expect("test binary"))
                        .args([
                            "--exact",
                            "execution::parallel::test_support::assert_leader_forwards_sigterm_to_isolated_descendant",
                            "--ignored",
                        ])
                        .env("RTI_TEST_READY_FILE", &leader_ready)
                        .env("RTI_TEST_DESC_PID_FILE", &desc_file)
                        .env("RTI_TEST_FORWARDED_FILE", &forwarded)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .process_group(0)
                        .spawn()
                        .expect("spawn leader probe");
                    let wait_leader = Instant::now();
                    while (!leader_ready.exists() || !desc_file.exists())
                        && wait_leader.elapsed() < Duration::from_secs(4)
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    let leader_status = stop_and_reap_with_poll(
                        &mut leader,
                        Duration::from_millis(450),
                        |_| Err(ExecutionError::Io(io::Error::other("entry-poll"))),
                    )
                    .expect("leader reap succeeds");
                    prop_assert!(leader_status.success());
                    prop_assert_eq!(fs::read(&forwarded).ok(), Some(b"forwarded".to_vec()));
                    let desc_pid = Pid::from_raw(
                        fs::read_to_string(&desc_file)
                            .expect("desc pid")
                            .trim()
                            .parse::<i32>()
                            .expect("valid desc pid"),
                    )
                    .expect("positive desc pid");
                    prop_assert_eq!(test_kill_process(desc_pid), Err(Errno::SRCH));

                    // Grace-end ECHILD skips SIGKILL right after grace expiration.
                    let end_ready = dir.path().join("end-ready");
                    let mut end_cmd = Command::new("/bin/sh");
                    end_cmd
                        .args(["-c", "trap '' TERM; : > \"$1\"; sleep 0.1", "_"])
                        .arg(&end_ready)
                        .process_group(0);
                    let mut end_child = end_cmd.spawn().expect("spawn grace-end echild");
                    let wait_end = Instant::now();
                    while !end_ready.exists() && wait_end.elapsed() < Duration::from_secs(4) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    let end_grace = Duration::from_millis(35);
                    let end_started = Instant::now();
                    let end_res = stop_and_reap_with_poll(&mut end_child, end_grace, |_| {
                        if end_started.elapsed() < end_grace {
                            Ok(false)
                        } else {
                            Err(ExecutionError::Io(io::Error::from_raw_os_error(
                                Errno::CHILD.raw_os_error(),
                            )))
                        }
                    });
                    let end_status = end_child.wait().expect("reap grace-end child");
                    let end_is_echild = matches!(
                        &end_res,
                        Err(ExecutionError::Io(io_err))
                            if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                    );
                    prop_assert!(end_is_echild);
                    prop_assert_eq!(end_status.code(), Some(EXIT_OK));

                    // Entry ECHILD sends neither SIGTERM nor SIGKILL.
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
                        .arg(&echild_marker)
                        .process_group(0);
                    let mut echild_child = echild_cmd.spawn().expect("spawn echild sleeper");
                    let wait_echild = Instant::now();
                    while !echild_ready.exists() && wait_echild.elapsed() < Duration::from_secs(4) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    let echild_res = stop_and_reap_with_poll(
                        &mut echild_child,
                        Duration::from_secs(5),
                        |_| {
                            Err(ExecutionError::Io(io::Error::from_raw_os_error(
                                Errno::CHILD.raw_os_error(),
                            )))
                        },
                    );
                    let status = echild_child.wait().expect("reap echild test child");
                    prop_assert!(echild_ready.exists());
                    let is_echild = matches!(
                        &echild_res,
                        Err(ExecutionError::Io(io_err))
                            if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                    );
                    prop_assert!(is_echild);
                    prop_assert_eq!(status.code(), Some(EXIT_OK));
                    prop_assert!(!echild_marker.exists());

                    // Mid-grace ECHILD sends SIGTERM then returns without SIGKILL.
                    let mid_ready = dir.path().join("mid-echild-ready");
                    let mid_marker = dir.path().join("mid-echild-term");
                    let mut mid_cmd = Command::new("/bin/sh");
                    mid_cmd
                        .args([
                            "-c",
                            "trap 'sleep 0.05; printf term > \"$2\"; exit 0' TERM; sleep 30 & : > \"$1\"; wait",
                            "_",
                        ])
                        .arg(&mid_ready)
                        .arg(&mid_marker)
                        .process_group(0);
                    let mut mid_child = mid_cmd.spawn().expect("spawn mid-grace echild");
                    let wait_mid = Instant::now();
                    while !mid_ready.exists() && wait_mid.elapsed() < Duration::from_secs(4) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    let mut first_mid_echild = true;
                    let mid_started = Instant::now();
                    let mid_res = stop_and_reap_with_poll(
                        &mut mid_child,
                        Duration::from_secs(5),
                        |_| {
                            if first_mid_echild {
                                first_mid_echild = false;
                                Ok(false)
                            } else {
                                Err(ExecutionError::Io(io::Error::from_raw_os_error(
                                    Errno::CHILD.raw_os_error(),
                                )))
                            }
                        },
                    );
                    prop_assert!(mid_started.elapsed() < Duration::from_secs(2));
                    let mid_status = mid_child.wait().expect("reap mid-grace child");
                    let mid_is_echild = matches!(
                        &mid_res,
                        Err(ExecutionError::Io(io_err))
                            if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                    );
                    prop_assert!(mid_is_echild);
                    prop_assert_eq!(mid_status.code(), Some(EXIT_OK));
                    prop_assert_eq!(fs::read(&mid_marker).ok(), Some(b"term".to_vec()));

                    // Disarmed WorkerChildGuard drops without signaling after ECHILD.
                    let disarmed_ready = dir.path().join("disarmed-ready");
                    let disarmed_marker = dir.path().join("disarmed-term");
                    let mut disarmed_cmd = Command::new("/bin/sh");
                    disarmed_cmd
                        .args([
                            "-c",
                            "trap 'printf term > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.1",
                            "_",
                        ])
                        .arg(&disarmed_ready)
                        .arg(&disarmed_marker)
                        .process_group(0);
                    let disarmed_child = disarmed_cmd.spawn().expect("spawn disarmed sleeper");
                    let disarmed_pid = Pid::from_raw(
                        i32::try_from(disarmed_child.id()).expect("pid fits i32"),
                    )
                    .expect("positive pid");
                    let mut disarmed_guard =
                        WorkerChildGuard::new(disarmed_child, Duration::from_millis(200));
                    let wait_disarmed = Instant::now();
                    while !disarmed_ready.exists()
                        && wait_disarmed.elapsed() < Duration::from_secs(4)
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    let guard_err = disarmed_guard.exited_without_reaping_with_poll(|_| {
                        Err(ExecutionError::Io(io::Error::from_raw_os_error(
                            Errno::CHILD.raw_os_error(),
                        )))
                    });
                    let disarmed_exited = disarmed_guard
                        .exited_without_reaping()
                        .expect("disarmed guard reports exited");
                    drop(disarmed_guard);
                    prop_assert!(disarmed_exited);
                    let (_reaped_pid, disarmed_status) =
                        waitpid(Some(disarmed_pid), WaitOptions::empty())
                            .expect("reap disarmed test child")
                            .expect("child exited cleanly");
                    prop_assert!(disarmed_ready.exists());
                    let guard_is_echild = matches!(
                        &guard_err,
                        Err(ExecutionError::Io(io_err))
                            if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                    );
                    prop_assert!(guard_is_echild);
                    prop_assert_eq!(disarmed_status.exit_status(), Some(EXIT_OK));
                    prop_assert!(!disarmed_marker.exists());
                }
            }
        }
    }

    mod cancel_on_drop {
        //! Property checks for `impl Drop for CancelOnDrop`.

        mod drop {
            use super::super::super::CancelOnDrop;
            use core::sync::atomic::{AtomicBool, Ordering};
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(32))]

                #[test]
                fn latches_if_and_only_if_initial_or_still_armed(
                    initial in any::<bool>(),
                    disarm in any::<bool>(),
                ) {
                    let flag = AtomicBool::new(initial);
                    {
                        let mut guard = CancelOnDrop::new(&flag);
                        if disarm {
                            guard.disarm();
                        }
                    }
                    prop_assert_eq!(flag.load(Ordering::Acquire), initial || !disarm);
                }
            }
        }
    }

    mod parallel_plan {
        //! Property checks for `ParallelPlan::write` round-trips and selection bounds.

        mod write {
            #![expect(
                clippy::expect_used,
                reason = "proptest ranges guarantee positive job counts and valid tempdirs"
            )]

            use super::super::super::{ExecutionError, ParallelPlan, Schedule};
            use core::num::NonZeroUsize;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const MIN_JOBS: usize = 2;
            const MAX_JOBS: usize = 16;

            proptest! {
                #![proptest_config(Config::with_cases(16))]

                #[test]
                fn round_trips_scheduled_plans_and_rejects_under_selected_counts(
                    jobs_raw in MIN_JOBS..=MAX_JOBS,
                    selected_count in MIN_JOBS..=MAX_JOBS,
                    suffix in "[a-z0-9_-]{1,8}",
                ) {
                    let jobs = NonZeroUsize::new(jobs_raw).expect("jobs");
                    let Schedule::Parallel(budget) = Schedule::from_jobs(Some(jobs), selected_count)
                    else {
                        prop_assert!(false, "jobs >= 2 and selected_count >= 2 yields Parallel");
                        return Ok(());
                    };
                    let dir = tempfile::tempdir().expect("tempdir");
                    let target = dir.path().join(format!("target-{suffix}"));
                    ParallelPlan::write(dir.path(), budget, selected_count, target.clone())
                        .expect("write valid plan");
                    let loaded = ParallelPlan::load(dir.path(), selected_count)
                        .expect("reload valid plan");
                    prop_assert_eq!(loaded.budget, budget);
                    prop_assert_eq!(&loaded.target, &target);
                    let too_few = budget.workers().get().checked_sub(1).expect("workers >= 2");
                    prop_assert!(matches!(
                        ParallelPlan::write(dir.path(), budget, too_few, target),
                        Err(ExecutionError::InvalidParallelPlan)
                    ));
                }
            }
        }
    }

    mod compatibility_fallback {
        //! Property checks for `compatibility_fallback` across generated tree OIDs, symlinks, and configs.

        use proptest::prelude::*;

        proptest! {
            #![proptest_config(super::super::test_support::cases(16))]

            #[test]
            fn distinguishes_clean_workspaces_from_ancestor_config_symlinks_and_sha256_policy(
                dir_name in "[a-z][a-z0-9]{1,8}",
                with_ancestor_cfg in any::<bool>(),
                with_abs_symlink in any::<bool>(),
            ) {
                for hash_kind in [
                    super::super::test_support::TreeHashKind::Sha1,
                    super::super::test_support::TreeHashKind::Sha256,
                ] {
                    for with_policy in [false, true] {
                        super::super::test_support::compatibility_fallback_property(
                            &dir_name,
                            super::super::test_support::CompatibilityPropertyCase {
                                hash_kind,
                                with_abs_symlink,
                                with_ancestor_cfg,
                                with_policy,
                            },
                        );
                    }
                }
            }
        }
    }

    mod parallel_coordinator {
        //! Parallel worker isolation and canonical report order across generated mutant batches.

        use proptest::prelude::*;

        const MIN_COUNT: usize = 2;
        const MAX_COUNT: usize = 5;
        const MIN_JOBS: usize = 2;
        const MAX_JOBS: usize = 4;

        proptest! {
            #![proptest_config(super::super::test_support::cases(3))]

            #[test]
            fn produces_sorted_results_and_preserves_live_source(
                prefix in "[a-z]{1,4}",
                count in MIN_COUNT..=MAX_COUNT,
                jobs in MIN_JOBS..=MAX_JOBS,
                proof_killed in any::<bool>(),
            ) {
                let ids: Vec<String> = (0..count)
                    .rev()
                    .map(|index| format!("{prefix}-{index}"))
                    .collect();
                super::super::test_support::coordinator_scenario(&ids, jobs, proof_killed);
            }

            #[test]
            #[expect(
                clippy::expect_used,
                reason = "supervise_worker teardown property fixture setup must succeed"
            )]
            fn stops_worker_before_returning_poll_error_across_messages(
                msg in "poll_[a-z0-9]{2,8}",
            ) {
                use super::super::{
                    ExecutionError, GitTreeId, Journal, WorkerChildGuard, WorkerSupervisor,
                    supervise_worker_with_poll,
                };
                use core::sync::atomic::AtomicBool;
                use core::time::Duration;
                use rustix::io::Errno;
                use rustix::process::{Pid, test_kill_process};
                use std::io;
                use std::os::unix::net::UnixListener;
                use std::os::unix::process::CommandExt as _;
                use std::process::Command;

                let dir = tempfile::Builder::new()
                    .prefix("rti-sup-")
                    .tempdir_in("/tmp")
                    .expect("short tempdir for unix socket");
                let listener = UnixListener::bind(dir.path().join("hook")).expect("bind socket");
                listener.set_nonblocking(true).expect("nonblocking socket");
                let tree = GitTreeId::try_new("0".repeat(40)).expect("tree id");
                let journal = Journal::create(dir.path(), &tree).expect("journal");
                let mut supervisor =
                    WorkerSupervisor::new(0, dir.path(), &[], &journal).expect("empty supervisor");
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "sleep 30"]).process_group(0);
                let spawned = cmd.spawn().expect("spawn live worker");
                let pid = Pid::from_raw(i32::try_from(spawned.id()).expect("pid fits i32"))
                    .expect("positive pid");
                let mut guard = WorkerChildGuard::new(spawned, Duration::from_millis(100));
                let global_cancel = AtomicBool::new(false);
                let local_cancel = AtomicBool::new(false);
                let err = supervise_worker_with_poll(
                    &mut supervisor,
                    &listener,
                    &mut guard,
                    &global_cancel,
                    &local_cancel,
                    |_| Err(ExecutionError::Io(io::Error::other(msg.clone()))),
                )
                .expect_err("injected poll error must propagate");
                let matched = matches!(
                    &err,
                    ExecutionError::Io(io_err) if io_err.to_string() == msg
                );
                prop_assert!(matched);
                prop_assert!(guard.child.is_none());
                prop_assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
            }

            #[test]
            #[expect(
                clippy::expect_used,
                reason = "supervise_worker lifecycle error property fixture must succeed"
            )]
            fn tears_down_worker_on_cancel_and_malformed_lifecycle_messages(
                payload in "bad_[a-z0-9]{2,8}",
            ) {
                use super::super::{
                    ExecutionError, GitTreeId, Journal, WorkerChildGuard, WorkerSupervisor,
                    supervise_worker_with_poll,
                };
                use core::sync::atomic::AtomicBool;
                use core::time::Duration;
                use rustix::io::Errno;
                use rustix::process::{Pid, test_kill_process};
                use std::io::Write as _;
                use std::net::Shutdown;
                use std::os::unix::net::{UnixListener, UnixStream};
                use std::os::unix::process::CommandExt as _;
                use std::process::Command;

                let dir = tempfile::Builder::new()
                    .prefix("rti-sup-")
                    .tempdir_in("/tmp")
                    .expect("short tempdir for unix socket");
                let sock_path = dir.path().join("hook");
                let listener = UnixListener::bind(&sock_path).expect("bind socket");
                listener.set_nonblocking(true).expect("nonblocking socket");
                let tree = GitTreeId::try_new("0".repeat(40)).expect("tree id");
                let journal = Journal::create(dir.path(), &tree).expect("journal");
                let mut supervisor =
                    WorkerSupervisor::new(0, dir.path(), &[], &journal).expect("empty supervisor");

                let mut cancel_cmd = Command::new("/bin/sh");
                cancel_cmd.args(["-c", "sleep 30"]).process_group(0);
                let cancel_child = cancel_cmd.spawn().expect("spawn cancel worker");
                let cancel_pid = Pid::from_raw(i32::try_from(cancel_child.id()).expect("pid"))
                    .expect("positive pid");
                let mut cancel_guard =
                    WorkerChildGuard::new(cancel_child, Duration::from_millis(80));
                let cancel_err = supervise_worker_with_poll(
                    &mut supervisor,
                    &listener,
                    &mut cancel_guard,
                    &AtomicBool::new(false),
                    &AtomicBool::new(true),
                    |_| Ok(false),
                );
                let is_cancelled = matches!(cancel_err, Err(ExecutionError::ParallelCancelled));
                prop_assert!(is_cancelled);
                prop_assert!(cancel_guard.child.is_none());
                prop_assert_eq!(test_kill_process(cancel_pid), Err(Errno::SRCH));

                let mut active_stream = UnixStream::connect(&sock_path).expect("connect active");
                active_stream
                    .write_all(payload.as_bytes())
                    .expect("write active malformed");
                active_stream
                    .shutdown(Shutdown::Write)
                    .expect("shutdown active");
                let mut active_cmd = Command::new("/bin/sh");
                active_cmd.args(["-c", "sleep 30"]).process_group(0);
                let active_child = active_cmd.spawn().expect("spawn active worker");
                let active_pid = Pid::from_raw(i32::try_from(active_child.id()).expect("pid"))
                    .expect("positive pid");
                let mut active_guard =
                    WorkerChildGuard::new(active_child, Duration::from_millis(80));
                let active_err = supervise_worker_with_poll(
                    &mut supervisor,
                    &listener,
                    &mut active_guard,
                    &AtomicBool::new(false),
                    &AtomicBool::new(false),
                    |_| Ok(false),
                );
                let is_active_json = matches!(active_err, Err(ExecutionError::Json(_)));
                prop_assert!(is_active_json);
                prop_assert!(active_guard.child.is_none());
                prop_assert_eq!(test_kill_process(active_pid), Err(Errno::SRCH));

                let mut post_cmd = Command::new("/bin/sh");
                post_cmd.args(["-c", "sleep 30"]).process_group(0);
                let post_child = post_cmd.spawn().expect("spawn post-exit worker");
                let post_pid = Pid::from_raw(i32::try_from(post_child.id()).expect("pid"))
                    .expect("positive pid");
                let mut post_guard = WorkerChildGuard::new(post_child, Duration::from_millis(80));
                let mut held_post_stream = None;
                let post_err = supervise_worker_with_poll(
                    &mut supervisor,
                    &listener,
                    &mut post_guard,
                    &AtomicBool::new(false),
                    &AtomicBool::new(false),
                    |_| {
                        let mut post_stream =
                            UnixStream::connect(&sock_path).expect("connect post");
                        post_stream
                            .write_all(payload.as_bytes())
                            .expect("write post malformed");
                        post_stream
                            .shutdown(Shutdown::Write)
                            .expect("shutdown post");
                        held_post_stream = Some(post_stream);
                        Ok(true)
                    },
                );
                drop(held_post_stream);
                let is_post_json = matches!(post_err, Err(ExecutionError::Json(_)));
                prop_assert!(is_post_json);
                prop_assert!(post_guard.child.is_none());
                prop_assert_eq!(test_kill_process(post_pid), Err(Errno::SRCH));
            }

            #[test]
            #[expect(
                clippy::expect_used,
                reason = "post-exit valid lifecycle property fixture setup must succeed"
            )]
            fn drains_valid_post_exit_lifecycle_message_across_ids(
                raw_id in "[a-z][a-z0-9]{1,6}",
            ) {
                use super::super::{
                    Challenge, GitTreeId, Journal, WorkerChildGuard, WorkerSupervisor,
                    supervise_worker_with_poll,
                };
                use crate::checkout::LifecyclePhase;
                use crate::mutation::{Candidate, MutantId, MutationCampaign};
                use crate::selection::TestPrefix;
                use crate::workspace::{PackageName, SourcePath, TargetKind, TargetName};
                use crate::{EditSpan, SourceSubstitution};
                use core::sync::atomic::AtomicBool;
                use core::time::Duration;
                use rustix::io::Errno;
                use rustix::process::{Pid, test_kill_process};
                use std::fs;
                use std::io::{Read as _, Write as _};
                use std::net::Shutdown;
                use std::os::unix::net::{UnixListener, UnixStream};
                use std::os::unix::process::CommandExt as _;
                use std::process::Command;
                use std::sync::Arc;

                let dir = tempfile::Builder::new()
                    .prefix("rti-post-")
                    .tempdir_in("/tmp")
                    .expect("short tempdir for unix socket");
                let sock_path = dir.path().join("hook");
                let listener = UnixListener::bind(&sock_path).expect("bind socket");
                listener.set_nonblocking(true).expect("nonblocking socket");
                fs::write(dir.path().join("a.rs"), b"pub fn f() -> u8 { 1 }\n").expect("write a.rs");
                let id = MutantId::try_new(raw_id).expect("mutant id");
                let challenge = Challenge {
                    candidate: Candidate {
                        id: id.clone(),
                        campaign: MutationCampaign::Rust,
                        package: PackageName::try_new(String::from("demo")).expect("pkg"),
                        file: SourcePath::try_new(String::from("a.rs")).expect("path"),
                        function: Some(String::from("f")),
                        substitution: Arc::new(
                            SourceSubstitution::try_new(
                                EditSpan::try_new(19, 20).expect("span"),
                                String::from("1"),
                                String::from("2"),
                            )
                            .expect("substitution"),
                        ),
                    },
                    external_property: None,
                    external_unit: None,
                    target_kind: TargetKind::Lib,
                    target_name: TargetName::try_new(String::from("demo")).expect("target"),
                    unit_prefixes: vec![
                        TestPrefix::try_new(String::from("tests::f::")).expect("u"),
                    ],
                    property_prefixes: vec![
                        TestPrefix::try_new(String::from("proptests::f::")).expect("p"),
                    ],
                    verus_verified: false,
                };
                let tree = GitTreeId::try_new("0".repeat(40)).expect("tree id");
                let journal = Journal::create(dir.path(), &tree).expect("journal");
                let mut supervisor =
                    WorkerSupervisor::new(0, dir.path(), &[challenge], &journal)
                        .expect("supervisor");
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "exit 0"]).process_group(0);
                let child = cmd.spawn().expect("spawn worker");
                let pid =
                    Pid::from_raw(i32::try_from(child.id()).expect("pid")).expect("positive pid");
                let mut guard = WorkerChildGuard::new(child, Duration::from_millis(80));
                let mut held_stream = None;
                let payload = serde_json::to_vec(&(LifecyclePhase::Prepare, &id)).expect("json");
                let status = supervise_worker_with_poll(
                    &mut supervisor,
                    &listener,
                    &mut guard,
                    &AtomicBool::new(false),
                    &AtomicBool::new(false),
                    |_| {
                        let mut stream =
                            UnixStream::connect(&sock_path).expect("connect post-exit");
                        stream.write_all(&payload).expect("write prepare");
                        stream.shutdown(Shutdown::Write).expect("shutdown write");
                        held_stream = Some(stream);
                        Ok(true)
                    },
                )
                .expect("valid post-exit lifecycle message drains cleanly");
                let mut reply = Vec::new();
                let _read = held_stream
                    .expect("stream opened")
                    .read_to_end(&mut reply)
                    .expect("read ok reply");
                prop_assert_eq!(reply, b"ok");
                prop_assert!(status.success() || status.code().is_none());
                prop_assert!(guard.child.is_none());
                prop_assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
            }
        }
    }
}
