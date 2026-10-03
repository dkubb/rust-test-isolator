//! The owned child-process boundary (ARCHITECTURE Sections 5 and 9.2).
//!
//! Every child an invocation starts is described by a value: the
//! program, an already validated argument vector, the directory it
//! runs in, and the exact environment it receives. Nothing else about
//! the process is exposed, so no adapter can smuggle in a shell, a
//! working directory of its own, or an inherited variable that
//! redirects build output into the repository.
//!
//! Output is bounded before it becomes evidence. A child that prints
//! a gigabyte cannot exhaust memory through this seam: the capture
//! retains a prefix inside the model's bound, records the total the
//! child produced, and derives truncation from the difference.
//!
//! The trait is the seam the scheduler and the adapters are written
//! against, so the whole execution path is testable with injected
//! results instead of real processes.

#![expect(
    clippy::implicit_return,
    reason = "the boundary uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible spawning is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the child lifecycle from request to bounded result"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 9.2 names the process boundary; the module keeps the documented spelling"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each boundary step is one named single-call helper so the mechanics stay reviewable"
)]

use crate::failure::FailureClass;
use crate::model::repository::{AbsolutePath, Error as RepositoryError, RepositoryPath};
use crate::model::task::{
    self, Capture, ExternalCommand, FailedExit, MAX_CAPTURE_BYTES, MAX_STRUCTURED_CAPTURE_BYTES,
    Observation,
};
#[cfg(unix)]
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::error;
use core::fmt;
use core::iter;
use core::num::{NonZeroU8, NonZeroU64};
use core::panic::AssertUnwindSafe;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use core::time::Duration;
#[cfg(test)]
use std::fs;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::panic::{catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard};
use std::thread;

#[cfg(unix)]
use rustix::fd::OwnedFd;
#[cfg(unix)]
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, RawMode, Stat, fchmod, fstat, lstat, major, minor,
    mkdirat, open, openat, statat, unlinkat,
};
#[cfg(unix)]
use rustix::io::{Errno, FdFlags, fcntl_getfd};
#[cfg(unix)]
use rustix::process::geteuid;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd};

/// The exit code of a child that succeeded.
const SUCCESS_CODE: i32 = 0;

/// Waits for one complete positive process identity or releases its waiter.
#[cfg(test)]
pub(crate) fn wait_for_process_identity(
    sentinel: &Path,
    release: &Path,
    attempts: usize,
) -> io::Result<Option<String>> {
    for _attempt in 0..attempts {
        if let Ok(identity) = fs::read_to_string(sentinel)
            && identity
                .parse::<u32>()
                .is_ok_and(|process_id| process_id > 0)
        {
            return Ok(Some(identity));
        }
        thread::sleep(Duration::from_millis(1));
    }
    fs::write(release, b"release")?;
    Ok(None)
}

/// The exact owner-only mode of an artifact directory.
#[cfg(unix)]
const ARTIFACT_DIRECTORY_MODE: RawMode = 0o700;

/// The exact owner-only mode of an artifact file.
#[cfg(unix)]
const ARTIFACT_FILE_MODE: RawMode = 0o600;

/// The complete no-follow capability set for opening an owned directory.
#[cfg(unix)]
const OWNED_DIRECTORY_OPEN_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The deterministic prefix of one configured child's complete-output root.
#[cfg(unix)]
pub(crate) const CONFIGURED_ARTIFACT_ROOT_PREFIX: &str = "rust-test-isolator-git-";

/// The exact local and aggregate allowance for one configured child.
#[cfg(unix)]
pub(crate) const CONFIGURED_ARTIFACT_LIMIT_BYTES: u64 = 16 * 1024 * 1024;

/// The environment variables removed from every child so an inherited
/// value cannot redirect build output or repository access.
pub const REMOVED_VARIABLES: [&str; 17] = [
    "CARGO_LLVM_COV",
    "CARGO_LLVM_COV_BUILD_DIR",
    "CARGO_LLVM_COV_SHOW_ENV",
    "CARGO_LLVM_COV_TARGET_DIR",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
    "CARGO_RESOLVER_LOCKFILE_PATH",
    "GIT_DIR",
    "GIT_INDEX_FILE",
    "GIT_WORK_TREE",
    "LLVM_PROFILE_FILE",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "__CARGO_LLVM_COV_RUSTC_WRAPPER",
    "__CARGO_LLVM_COV_RUSTC_WRAPPER_CRATE_NAMES",
    "__CARGO_LLVM_COV_RUSTC_WRAPPER_RUSTFLAGS",
];

/// The environment that confines Cargo build artifacts to one owned target
/// directory while sharing one invocation-owned dependency resolution.
#[inline]
#[must_use]
pub(crate) fn cargo_environment(target_directory: &Path, lockfile: &Path) -> Vec<(String, String)> {
    vec![
        (
            "CARGO_TARGET_DIR".to_owned(),
            target_directory.to_string_lossy().into_owned(),
        ),
        (
            "CARGO_BUILD_BUILD_DIR".to_owned(),
            target_directory.to_string_lossy().into_owned(),
        ),
        (
            "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
            lockfile.to_string_lossy().into_owned(),
        ),
    ]
}

/// Why one invocation stopped admitting and running children.
#[expect(
    clippy::exhaustive_enums,
    reason = "the cancellation cause set is closed; new causes must break every admission policy"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancellationCause {
    /// A decisive task result activated fail-fast policy.
    FailFast,
    /// The invocation owner requested interruption.
    Interrupt,
}

/// The private monotonic state of one cancellation authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancellationState {
    /// No cancellation cause has closed admission.
    Open,
    /// Fail-fast policy closed admission.
    FailFast,
    /// Caller interruption closed admission and outranks fail-fast.
    Interrupt,
    /// The registration lock was poisoned, so operation must fail closed.
    Poisoned,
}

/// One atomic observation of the invocation cancellation authority.
///
/// Pipeline terminalization uses this closed snapshot so an interrupt cannot
/// arrive between separate cause and requested-state reads and masquerade as
/// poisoned cancellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancellationSnapshot {
    /// No cancellation cause has closed admission.
    Open,
    /// One typed cause has closed admission.
    Requested(CancellationCause),
    /// The registration lock was poisoned, so terminalization must refuse.
    Poisoned,
}

impl CancellationState {
    /// Recovers the only states this module writes to the atomic carrier.
    const fn from_byte(value: u8) -> Self {
        match value {
            0 => Self::Open,
            1 => Self::FailFast,
            2 => Self::Interrupt,
            _ => Self::Poisoned,
        }
    }

    /// Encodes the private state without a fallible numeric conversion.
    const fn byte(self) -> u8 {
        match self {
            Self::Open => 0,
            Self::FailFast => 1,
            Self::Interrupt => 2,
            Self::Poisoned => 3,
        }
    }
}

/// The shared request to stop starting children and stop admitted children.
///
/// Fail-fast cancellation is explicit: the scheduler requests it once, every
/// adapter checks it before its next start, and a process-owning executor
/// retains one notification registration through reap and both drain joins.
#[derive(Debug, Default)]
pub struct Cancellation {
    /// The monotonic typed cancellation state.
    state: AtomicU8,
    /// Every admitted owned child still able to receive the request.
    registrations: Mutex<Vec<RegisteredCancellation>>,
}

/// One active child notification retained by the shared cancellation token.
#[derive(Debug)]
struct RegisteredCancellation {
    /// The unforgeable identity of this registration lifetime.
    token: Arc<CancellationRegistrationToken>,
    /// The exact owned-child lifecycle receiving cancellation.
    sender: mpsc::Sender<DrainMessage>,
}

/// The unforgeable identity of one active cancellation registration.
#[derive(Debug)]
struct CancellationRegistrationToken;

/// One affine active-child registration removed when its lifecycle returns.
#[derive(Debug)]
struct CancellationRegistration<'cancellation> {
    /// The exact shared cancellation authority.
    cancellation: &'cancellation Cancellation,
    /// The unforgeable identity retained in the authority's active set.
    token: Arc<CancellationRegistrationToken>,
}

/// Whether cancellation admitted one exact owned child start.
enum CancellationAdmission<'cancellation, Started> {
    /// Cancellation was already requested, so no child may start.
    BeforeStart,
    /// The started child and registration retained through reap and joins.
    Started {
        /// The exact authority created at the linearized start boundary.
        started: Started,
        /// The exact active registration retained through reap and both joins.
        registration: CancellationRegistration<'cancellation>,
    },
}

impl Cancellation {
    /// A cancellation nobody has requested yet.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(CancellationState::Open.byte()),
            registrations: Mutex::new(Vec::new()),
        }
    }

    /// Requests fail-fast cancellation after a decisive task result.
    #[inline]
    pub fn request(&self) {
        self.transition(CancellationCause::FailFast);
    }

    /// Requests caller-owned interruption of the invocation.
    #[inline]
    pub fn interrupt(&self) {
        self.transition(CancellationCause::Interrupt);
    }

    /// Whether cancellation has been requested.
    #[inline]
    #[must_use]
    pub fn requested(&self) -> bool {
        self.state() != CancellationState::Open
    }

    /// The typed cause that closed admission, when cancellation was requested.
    #[inline]
    #[must_use]
    pub fn cause(&self) -> Option<CancellationCause> {
        match self.state() {
            CancellationState::Open | CancellationState::Poisoned => None,
            CancellationState::FailFast => Some(CancellationCause::FailFast),
            CancellationState::Interrupt => Some(CancellationCause::Interrupt),
        }
    }

    /// Whether caller-owned interruption closed admission.
    #[inline]
    #[must_use]
    pub fn interrupted(&self) -> bool {
        self.cause() == Some(CancellationCause::Interrupt)
    }

    /// Atomically snapshots the terminal cancellation determinant.
    #[inline]
    #[must_use]
    pub(crate) fn snapshot(&self) -> CancellationSnapshot {
        match self.state() {
            CancellationState::Open => CancellationSnapshot::Open,
            CancellationState::FailFast => {
                CancellationSnapshot::Requested(CancellationCause::FailFast)
            }
            CancellationState::Interrupt => {
                CancellationSnapshot::Requested(CancellationCause::Interrupt)
            }
            CancellationState::Poisoned => CancellationSnapshot::Poisoned,
        }
    }

    /// Applies the monotonic cause transition under the registration lock.
    fn transition(&self, cause: CancellationCause) {
        let mut registrations = self.registrations();
        let current = self.state();
        let next = match (current, cause) {
            (CancellationState::Open, CancellationCause::FailFast) => CancellationState::FailFast,
            (
                CancellationState::Open | CancellationState::FailFast,
                CancellationCause::Interrupt,
            ) => CancellationState::Interrupt,
            _ => return,
        };
        self.state.store(next.byte(), Ordering::SeqCst);
        if current == CancellationState::Open {
            notify_registered(&mut registrations);
        }
    }

    /// Loads the private state from the module-owned atomic carrier.
    fn state(&self) -> CancellationState {
        CancellationState::from_byte(self.state.load(Ordering::SeqCst))
    }

    /// Linearizes registration and one owned child start under the same lock.
    fn admit<Started, Failure>(
        &self,
        sender: mpsc::Sender<DrainMessage>,
        start: impl FnOnce() -> Result<Started, Failure>,
    ) -> Result<CancellationAdmission<'_, Started>, Failure> {
        let mut registrations = self.registrations();
        if self.requested() {
            return Ok(CancellationAdmission::BeforeStart);
        }
        let token = Arc::new(CancellationRegistrationToken);
        registrations.push(RegisteredCancellation {
            token: Arc::clone(&token),
            sender,
        });
        let started = match start() {
            Ok(started) => started,
            Err(failure) => {
                registrations.retain(|registered| !Arc::ptr_eq(&registered.token, &token));
                return Err(failure);
            }
        };
        drop(registrations);
        Ok(CancellationAdmission::Started {
            started,
            registration: CancellationRegistration {
                cancellation: self,
                token,
            },
        })
    }

    /// Locks the registration set, treating poison as cancellation.
    fn registrations(&self) -> MutexGuard<'_, Vec<RegisteredCancellation>> {
        match self.registrations.lock() {
            Ok(registrations) => registrations,
            Err(poisoned) => {
                self.state
                    .store(CancellationState::Poisoned.byte(), Ordering::SeqCst);
                let mut registrations = poisoned.into_inner();
                notify_registered(&mut registrations);
                registrations
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the compiler-owned pin_drop default is not a callable stable surface"
)]
impl Drop for CancellationRegistration<'_> {
    fn drop(&mut self) {
        self.cancellation
            .registrations()
            .retain(|registered| !Arc::ptr_eq(&registered.token, &self.token));
    }
}

/// Notifies and consumes every child registered at cancellation time.
fn notify_registered(registrations: &mut Vec<RegisteredCancellation>) {
    for registered in registrations.drain(..) {
        let _send_result = registered.sender.send(DrainMessage::CancellationRequested);
    }
}

/// Materializes registration-lock poison for deterministic fail-closed tests.
#[cfg(test)]
#[expect(
    clippy::panic,
    reason = "the private test seam must unwind while holding the lock to create real mutex poison"
)]
pub(crate) fn materialize_cancellation_poison(cancellation: &Cancellation) {
    let _poison = catch_unwind(AssertUnwindSafe(|| {
        let _guard = match cancellation.registrations.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        panic!("the cancellation poison witness unwinds while owning the lock");
    }));
    drop(cancellation.registrations());
}

/// One failure while running a child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnFailure {
    /// The rendered command that never started.
    command: String,
    /// The rendered operating-system refusal.
    detail: String,
}

impl SpawnFailure {
    /// Binds one failed spawn to its exact command and refusal.
    #[inline]
    #[must_use]
    const fn new(command: String, detail: String) -> Self {
        Self { command, detail }
    }

    /// The exact command that never started.
    #[inline]
    #[must_use]
    pub fn command(&self) -> &str {
        &self.command
    }

    /// The exact operating-system refusal.
    #[inline]
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// Projects the closed spawn cause into the ordinary public error.
    fn into_error(self) -> Error {
        Error::Spawn {
            command: self.command,
            detail: self.detail,
        }
    }
}

impl fmt::Display for SpawnFailure {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} could not run: {}", self.command, self.detail)
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the spawn cause has no deeper source"
)]
impl error::Error for SpawnFailure {}

/// One ordinary refusal known to occur only after a child started and became
/// quiescent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OrdinaryChildFailure {
    /// The child's bounded output could not enter the model.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "structured capture refusal is a private projection seam"
        )
    )]
    Capture {
        /// The rendered command.
        command: String,
        /// The exact model refusal.
        source: task::Error,
    },
    /// Standard output could not be drained.
    ReadStdout {
        /// The rendered command.
        command: String,
        /// The exact input/output refusal.
        detail: String,
    },
    /// Standard error could not be drained.
    ReadStderr {
        /// The rendered command.
        command: String,
        /// The exact input/output refusal.
        detail: String,
    },
    /// The started child could not complete one lifecycle operation.
    Lifecycle {
        /// The rendered command.
        command: String,
        /// The refused lifecycle operation.
        operation: &'static str,
        /// The rendered operating-system or thread refusal.
        detail: String,
    },
}

impl OrdinaryChildFailure {
    /// Projects the closed post-start cause into its unchanged public error.
    fn into_error(self) -> Error {
        match self {
            Self::Capture { command, source } => Error::Capture { command, source },
            Self::ReadStdout { command, detail } => Error::ReadStdout { command, detail },
            Self::ReadStderr { command, detail } => Error::ReadStderr { command, detail },
            Self::Lifecycle {
                command,
                operation,
                detail,
            } => Error::Lifecycle {
                command,
                operation,
                detail,
            },
        }
    }
}

/// One failure while running a child process or retaining its artifact.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the child refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Artifact setup failed before a child started.
    ArtifactSetup {
        /// The complete refused request.
        request: Box<ArtifactRequest>,
        /// The typed primary refusal.
        cause: ArtifactCause,
    },
    /// Artifact execution failed after the child started and was reaped.
    ArtifactExecution {
        /// The complete request, cause, child, and partial artifact evidence.
        failure: Box<ArtifactFailure>,
    },
    /// A generated artifact request was refused before its child started.
    GeneratedArtifactSetup {
        /// The complete refused generated request.
        request: Box<GeneratedArtifactRequest>,
        /// The typed primary refusal.
        cause: ArtifactCause,
    },
    /// A generated artifact child never started and setup rollback completed
    /// or retained exact cleanup refusals.
    GeneratedArtifactSpawn {
        /// The consumed request, typed spawn cause, and rollback evidence.
        failure: Box<GeneratedArtifactSpawnFailure>,
    },
    /// A generated artifact child started and became quiescent but ordinary
    /// child evidence could not be completed.
    GeneratedArtifactChild {
        /// The consumed request and exact ordinary post-start refusal.
        failure: Box<GeneratedArtifactChildFailure>,
    },
    /// A reaped child left a generated artifact that could not enter the
    /// complete-artifact boundary.
    GeneratedArtifact {
        /// The exact request, cause, and reaped child evidence.
        failure: Box<GeneratedArtifactFailure>,
    },
    /// The child could not be started.
    Spawn {
        /// The rendered command.
        command: String,
        /// The rendered operating-system failure.
        detail: String,
    },
    /// The child's output could not be recorded within the model's
    /// bounds.
    Capture {
        /// The rendered command.
        command: String,
        /// The underlying model failure.
        source: task::Error,
    },
    /// Standard output could not be drained.
    ReadStdout {
        /// The rendered command.
        command: String,
        /// The rendered input/output failure.
        detail: String,
    },
    /// Standard error could not be drained.
    ReadStderr {
        /// The rendered command.
        command: String,
        /// The rendered input/output failure.
        detail: String,
    },
    /// An already-started child could not be stopped, reaped, or
    /// joined safely.
    Lifecycle {
        /// The rendered command.
        command: String,
        /// The refused lifecycle operation.
        operation: &'static str,
        /// The rendered operating-system or thread failure.
        detail: String,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        FailureClass::Tooling
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ArtifactSetup { request, cause } => write!(
                f,
                "{} could not prepare complete output at {}: {cause}",
                request.child().rendered(),
                request.stdout().path().display()
            ),
            Self::ArtifactExecution { failure } => write!(
                f,
                "{} left {} partial bytes at {}: {}",
                failure.request().child().rendered(),
                failure.partial().total_bytes(),
                failure.partial().path().display(),
                failure.cause()
            ),
            Self::GeneratedArtifactSetup { request, cause } => write!(
                f,
                "{} could not prepare generated output at {}: {cause}",
                request.child().rendered(),
                request.output().path().display()
            ),
            Self::GeneratedArtifactSpawn { failure } => {
                let rollback = if failure.rollback_refusals().next().is_some() {
                    "; setup rollback was incomplete"
                } else {
                    ""
                };
                write!(
                    f,
                    "{} could not start generated output at {}{rollback}",
                    failure.request().child().rendered(),
                    failure.request().output().path().display()
                )
            }
            Self::GeneratedArtifactChild { failure } => write!(
                f,
                "{} could not complete generated output at {}",
                failure.request().child().rendered(),
                failure.request().output().path().display()
            ),
            Self::GeneratedArtifact { failure } => write!(
                f,
                "{} left an invalid generated artifact at {}: {}",
                failure.request().child().rendered(),
                failure.request().output().path().display(),
                failure.cause()
            ),
            Self::Spawn { command, detail } => {
                write!(f, "{command} could not run: {detail}")
            }
            Self::Capture { command, source } => {
                write!(f, "{command} produced unrecordable output: {source}")
            }
            Self::ReadStdout { command, detail } => {
                write!(f, "{command} stdout could not be read: {detail}")
            }
            Self::ReadStderr { command, detail } => {
                write!(f, "{command} stderr could not be read: {detail}")
            }
            Self::Lifecycle {
                command,
                operation,
                detail,
            } => write!(f, "{command} could not {operation}: {detail}"),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {
    #[inline]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Capture { source, .. } => Some(source),
            Self::GeneratedArtifactSpawn { failure } => Some(failure.cause()),
            Self::GeneratedArtifactChild { failure } => Some(failure.cause()),
            Self::ArtifactExecution { .. }
            | Self::ArtifactSetup { .. }
            | Self::GeneratedArtifactSetup { .. }
            | Self::GeneratedArtifact { .. }
            | Self::Spawn { .. }
            | Self::ReadStdout { .. }
            | Self::ReadStderr { .. }
            | Self::Lifecycle { .. } => None,
        }
    }
}

/// One fully described child process.
#[expect(
    clippy::exhaustive_structs,
    reason = "a request is exactly its command, directory, environment, and stdout-capture policy: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildRequest {
    /// The program to run.
    pub program: String,
    /// The already validated argument vector.
    pub arguments: Vec<String>,
    /// The directory the child runs in.
    pub directory: PathBuf,
    /// The environment entries the child receives, over a scrubbed
    /// base.
    pub environment: Vec<(String, String)>,
    /// The bounded retention policy for standard output.
    pub stdout_capture: StdoutCapture,
}

impl ChildRequest {
    /// The rendered command, for diagnostics.
    #[inline]
    #[must_use]
    pub fn rendered(&self) -> String {
        format!("{} {}", self.program, self.arguments.join(" "))
    }
}

/// The bounded retention policy for one child's standard output.
#[expect(
    clippy::exhaustive_enums,
    reason = "stdout is either diagnostic text or one complete structured document: a new policy must break every request"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdoutCapture {
    /// Retain the ordinary diagnostic prefix.
    Diagnostic,
    /// Retain a larger, still-bounded structured document.
    Structured,
}

impl StdoutCapture {
    /// The exact byte bound this policy retains.
    #[inline]
    #[must_use]
    pub const fn limit(self) -> usize {
        match self {
            Self::Diagnostic => MAX_CAPTURE_BYTES,
            Self::Structured => MAX_STRUCTURED_CAPTURE_BYTES,
        }
    }
}

/// How one child ended.
#[expect(
    clippy::exhaustive_enums,
    reason = "a child either succeeded or did not: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completion {
    /// The child exited zero.
    Succeeded,
    /// The child exited non-zero or died on a signal.
    Failed {
        /// The unsuccessful exit.
        exit: FailedExit,
    },
}

/// One bounded child result.
#[expect(
    clippy::exhaustive_structs,
    reason = "a result is exactly its completion and its bounded observation: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildResult {
    /// How the child ended.
    pub completion: Completion,
    /// The bounded captures of both streams.
    pub observation: Observation,
}

/// One stable filesystem-object identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArtifactIdentity {
    /// The major number of the containing device.
    device_major: u32,
    /// The minor number of the containing device.
    device_minor: u32,
    /// The inode number on that device.
    inode: u64,
    /// The owning user identifier.
    owner: u32,
}

/// One immutable invocation-root identity retained across cleanup.
#[derive(Debug)]
pub(crate) struct OwnedRootIdentity {
    /// The canonical diagnostic path bound when this capability was opened.
    path: AbsolutePath,
    /// The open descriptor pinning the original filesystem object.
    #[cfg(unix)]
    directory: OwnedFd,
    /// The exact device, inode, and owner captured before cleanup.
    #[cfg(unix)]
    identity: ArtifactIdentity,
    /// The exact owner-only mode captured before cleanup.
    #[cfg(unix)]
    mode: RawMode,
    /// The next unique complete-output child below this invocation root.
    #[cfg(unix)]
    next_child: AtomicU64,
    /// Serializes child-root construction through this exact capability.
    #[cfg(unix)]
    child_setup: Mutex<()>,
}

/// Why a refused cleanup cannot prove that its original root remains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnedRootRetentionError {
    /// The lexical root no longer exists.
    #[cfg(unix)]
    Missing,
    /// The lexical root resolves to another filesystem object.
    #[cfg(unix)]
    Replaced,
    /// The lexical root has another filesystem kind.
    #[cfg(unix)]
    WrongType {
        /// The observed filesystem kind.
        actual: &'static str,
    },
    /// The lexical root has another owner.
    #[cfg(unix)]
    WrongOwner {
        /// The effective user captured before cleanup.
        expected: u32,
        /// The owner observed after cleanup refused.
        actual: u32,
    },
    /// The lexical root no longer has its exact owner-only mode.
    #[cfg(unix)]
    WrongMode {
        /// The owner-only mode captured before cleanup.
        expected: RawMode,
        /// The mode observed after cleanup refused.
        actual: RawMode,
    },
    /// Root revalidation itself refused.
    #[cfg(unix)]
    Inspection {
        /// The rendered operating-system refusal.
        detail: String,
    },
    /// This platform cannot prove retained lexical-entry identity.
    #[cfg(not(unix))]
    UnsupportedPlatform,
}

impl OwnedRootIdentity {
    /// Captures one no-follow descriptor and its complete root invariants.
    #[cfg(unix)]
    pub(crate) fn capture(path: AbsolutePath) -> Result<Self, ArtifactCause> {
        let display = PathBuf::from(path.to_string());
        open(&display, OWNED_DIRECTORY_OPEN_FLAGS, Mode::empty())
            .map_err(|source| root_open_cause(&display, source))
            .and_then(|directory| verify_cloexec(&directory, &display).map(|()| directory))
            .and_then(|directory| {
                fstat(&directory)
                    .map_err(root_inspection_cause)
                    .map(|stat| (directory, stat))
            })
            .and_then(|(directory, stat)| {
                verify_directory(&display, &stat, ARTIFACT_DIRECTORY_MODE)
                    .map(|()| (directory, stat))
            })
            .map(|(directory, stat)| Self {
                path,
                directory,
                identity: artifact_identity(&stat),
                mode: artifact_mode(&stat),
                next_child: AtomicU64::new(0),
                child_setup: Mutex::new(()),
            })
    }

    /// Retains a portable fail-closed marker when Unix proof is unavailable.
    #[cfg(not(unix))]
    pub(crate) const fn capture(path: AbsolutePath) -> Result<Self, ArtifactCause> {
        Ok(Self { path })
    }

    /// The canonical path bound to this exact retained root object.
    #[inline]
    #[must_use]
    pub(crate) const fn path(&self) -> &AbsolutePath {
        &self.path
    }

    /// Creates one configured child's executor without pathname reopening.
    #[cfg(unix)]
    pub(crate) fn create_artifact_executor(
        &self,
    ) -> Result<ProcessArtifactExecutor, ArtifactCause> {
        self.create_artifact_executor_with_transitions(
            configured_artifact_path,
            |_| {},
            |_| {},
            |_| {},
        )
    }

    /// Refuses configured artifact-root creation without Unix capabilities.
    #[cfg(not(unix))]
    pub(crate) const fn create_artifact_executor(
        &self,
    ) -> Result<ProcessArtifactExecutor, ArtifactCause> {
        Err(ArtifactCause::UnsupportedPlatform {
            operation: "create configured artifact root",
        })
    }

    /// Runs deterministic transitions after child creation and identity capture.
    #[cfg(unix)]
    fn create_artifact_executor_with_transitions(
        &self,
        compose: impl FnOnce(&AbsolutePath, &str) -> Result<AbsolutePath, ArtifactCause>,
        after_create: impl FnOnce(&Path),
        after_identify: impl FnOnce(&Path),
        after_open: impl FnOnce(&OwnedFd),
    ) -> Result<ProcessArtifactExecutor, ArtifactCause> {
        let _setup = self
            .child_setup
            .lock()
            .map_err(|source| ArtifactCause::Io {
                operation: "lock configured artifact-root setup",
                detail: source.to_string(),
            })?;
        let parent = PathBuf::from(self.path.to_string());
        verify_directory_capability(&self.directory, self.identity, &parent)?;
        self.revalidate_lexical_creation_root()?;
        let index = self
            .next_child
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current.checked_add(1)
            })
            .map_err(|_current| ArtifactCause::Io {
                operation: "allocate configured artifact root",
                detail: "the child-root sequence is exhausted".to_owned(),
            })?;
        let name = format!("{CONFIGURED_ARTIFACT_ROOT_PREFIX}{index}");
        let path = compose(&self.path, &name)?;
        let display = PathBuf::from(path.to_string());
        mkdirat(
            &self.directory,
            &name,
            Mode::from_raw_mode(ARTIFACT_DIRECTORY_MODE),
        )
        .map_err(|source| {
            component_open_cause(
                self.directory.as_fd(),
                &name,
                &display,
                "create configured artifact root",
                ArtifactComponent::Parent,
                source,
            )
        })?;
        after_create(&display);
        let created = statat(&self.directory, &name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(configured_artifact_identification_cause)?;
        verify_directory_owner(&display, &created)?;
        let expected_identity = artifact_identity(&created);
        after_identify(&display);
        let directory = openat(
            &self.directory,
            &name,
            OWNED_DIRECTORY_OPEN_FLAGS,
            Mode::empty(),
        )
        .map_err(|source| {
            component_open_cause(
                self.directory.as_fd(),
                &name,
                &display,
                "open configured artifact root",
                ArtifactComponent::Parent,
                source,
            )
        })?;
        after_open(&directory);
        let root = OwnedArtifactRoot::from_created(path, directory, expected_identity)?;
        let limit = NonZeroU64::new(CONFIGURED_ARTIFACT_LIMIT_BYTES).unwrap_or(NonZeroU64::MIN);
        Ok(ProcessArtifactExecutor {
            root,
            budget: ArtifactBudget::new(limit),
        })
    }

    /// Refuses a lexical entry that no longer names the retained root.
    #[cfg(unix)]
    fn revalidate_lexical_creation_root(&self) -> Result<(), ArtifactCause> {
        let path = PathBuf::from(self.path.to_string());
        let stat = statat(CWD, &path, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(configured_artifact_revalidation_cause)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink {
            return Err(ArtifactCause::Symlink { path });
        }
        verify_directory(&path, &stat, ARTIFACT_DIRECTORY_MODE)?;
        if artifact_identity(&stat) == self.identity {
            Ok(())
        } else {
            Err(ArtifactCause::IdentityChanged { path })
        }
    }

    /// Revalidates the no-follow lexical entry against the pinned root.
    #[cfg(unix)]
    #[expect(
        clippy::return_and_then,
        reason = "the flat result chain keeps every retention transition injectable and branch-free"
    )]
    pub(crate) fn revalidate(&self) -> Result<(), OwnedRootRetentionError> {
        let path = PathBuf::from(self.path.to_string());
        fstat(&self.directory)
            .map_err(root_retention_inspection)
            .and_then(|pinned| revalidate_root_stat(self, &pinned))
            .and_then(|()| observed_root_stat(statat(CWD, &path, AtFlags::SYMLINK_NOFOLLOW)))
            .and_then(|observed| revalidate_root_stat(self, &observed).map(|()| observed))
            .and_then(|observed| {
                if artifact_identity(&observed) == self.identity {
                    Ok(())
                } else {
                    Err(OwnedRootRetentionError::Replaced)
                }
            })
    }

    /// Refuses unprovable retention rather than weakening the contract.
    #[cfg(not(unix))]
    pub(crate) const fn revalidate(&self) -> Result<(), OwnedRootRetentionError> {
        Err(OwnedRootRetentionError::UnsupportedPlatform)
    }
}

/// Composes one configured child path without weakening its path grammar.
#[cfg(unix)]
fn configured_artifact_path(
    parent: &AbsolutePath,
    name: &str,
) -> Result<AbsolutePath, ArtifactCause> {
    let relative = RepositoryPath::parse(name).map_err(configured_artifact_composition_cause)?;
    parent
        .join(&relative)
        .map_err(configured_artifact_composition_cause)
}

/// Adapts one configured child-path composition refusal.
#[cfg(unix)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Result::map_err passes its owned repository error to the adapter"
)]
fn configured_artifact_composition_cause(source: RepositoryError) -> ArtifactCause {
    ArtifactCause::Io {
        operation: "compose configured artifact root",
        detail: source.to_string(),
    }
}

/// Adapts one configured child identity inspection refusal.
#[cfg(unix)]
fn configured_artifact_identification_cause(source: Errno) -> ArtifactCause {
    ArtifactCause::Io {
        operation: "identify configured artifact root",
        detail: source.to_string(),
    }
}

/// Adapts one lexical invocation-root inspection refusal.
#[cfg(unix)]
fn configured_artifact_revalidation_cause(source: Errno) -> ArtifactCause {
    ArtifactCause::Io {
        operation: "revalidate configured artifact parent",
        detail: source.to_string(),
    }
}

/// Adapts one descriptor inspection refusal while capturing root authority.
#[cfg(unix)]
fn root_inspection_cause(source: Errno) -> ArtifactCause {
    ArtifactCause::Io {
        operation: "inspect invocation root",
        detail: source.to_string(),
    }
}

/// Adapts one descriptor inspection refusal while revalidating root authority.
#[cfg(unix)]
fn root_retention_inspection(source: Errno) -> OwnedRootRetentionError {
    OwnedRootRetentionError::Inspection {
        detail: source.to_string(),
    }
}

/// Classifies one no-follow lexical-root inspection.
#[cfg(unix)]
fn observed_root_stat(observed: Result<Stat, Errno>) -> Result<Stat, OwnedRootRetentionError> {
    match observed {
        Ok(stat) => Ok(stat),
        Err(Errno::NOENT) => Err(OwnedRootRetentionError::Missing),
        Err(source) => Err(OwnedRootRetentionError::Inspection {
            detail: source.to_string(),
        }),
    }
}

/// Verifies one root snapshot against every captured invariant.
#[cfg(unix)]
fn revalidate_root_stat(
    expected: &OwnedRootIdentity,
    actual: &Stat,
) -> Result<(), OwnedRootRetentionError> {
    let actual_kind = FileType::from_raw_mode(actual.st_mode);
    if actual_kind != FileType::Directory {
        return Err(OwnedRootRetentionError::WrongType {
            actual: artifact_kind(actual_kind),
        });
    }
    if actual.st_uid != expected.identity.owner {
        return Err(OwnedRootRetentionError::WrongOwner {
            expected: expected.identity.owner,
            actual: actual.st_uid,
        });
    }
    let mode = artifact_mode(actual);
    if mode != expected.mode {
        return Err(OwnedRootRetentionError::WrongMode {
            expected: expected.mode,
            actual: mode,
        });
    }
    Ok(())
}

/// One unforgeable root-instance identity.
#[derive(Debug)]
struct RootToken;

/// The closed filesystem-kind expectation for one descriptor-relative open.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactComponent {
    /// A directory on the path to the artifact leaf.
    Parent,
    /// The create-new artifact file itself.
    Leaf,
}

/// One parent object pinned for the complete root lifetime.
#[cfg(unix)]
#[derive(Debug)]
struct ParentCapability {
    /// The retained descriptor that prevents object identity reuse.
    directory: OwnedFd,
    /// The exact object identity pinned by `directory`.
    identity: ArtifactIdentity,
}

/// One invocation-owned directory capability for complete artifacts.
///
/// The diagnostic pathname never authorizes a later operation. The one open
/// descriptor and its object identity are the authority for every descendant.
#[derive(Debug)]
pub(crate) struct OwnedArtifactRoot {
    /// The original root pathname, retained only for diagnostics.
    path: AbsolutePath,
    /// The one opened root authority.
    #[cfg(unix)]
    directory: OwnedFd,
    /// The exact object opened as the root.
    identity: ArtifactIdentity,
    /// The unforgeable identity of this root-opening lifetime.
    token: Arc<RootToken>,
    /// Every parent pathname component pinned for this root lifetime.
    #[cfg(unix)]
    ledger: Mutex<BTreeMap<PathBuf, ParentCapability>>,
    /// Serializes the complete setup, rollback, and return transaction.
    ///
    /// This constructs quiescence only among callers using this root. The
    /// contract additionally requires same-UID namespace actors outside this
    /// capability to remain quiescent for the complete transaction because
    /// POSIX cannot atomically create a directory and return its descriptor.
    #[cfg(unix)]
    setup: Mutex<()>,
}

impl OwnedArtifactRoot {
    /// Constructs one root from the exact descriptor created by its parent.
    #[cfg(unix)]
    fn from_created(
        path: AbsolutePath,
        directory: OwnedFd,
        expected_identity: ArtifactIdentity,
    ) -> Result<Self, ArtifactCause> {
        Self::from_created_with_operations(
            path,
            directory,
            expected_identity,
            &mut |descriptor, display| verify_cloexec(descriptor, display),
            &mut |descriptor| fstat(descriptor),
            &mut |descriptor, mode| fchmod(descriptor, mode),
            &mut |descriptor| fstat(descriptor),
        )
    }

    /// Constructs one created root through injectable descriptor operations.
    #[cfg(unix)]
    fn from_created_with_operations(
        path: AbsolutePath,
        directory: OwnedFd,
        expected_identity: ArtifactIdentity,
        inspect_flags: &mut dyn FnMut(&OwnedFd, &Path) -> Result<(), ArtifactCause>,
        inspect_before: &mut dyn FnMut(&OwnedFd) -> Result<Stat, Errno>,
        restrict: &mut dyn FnMut(&OwnedFd, Mode) -> Result<(), Errno>,
        inspect_after: &mut dyn FnMut(&OwnedFd) -> Result<Stat, Errno>,
    ) -> Result<Self, ArtifactCause> {
        let display = PathBuf::from(path.to_string());
        inspect_flags(&directory, &display)?;
        let before = inspect_before(&directory).map_err(configured_root_inspection_cause)?;
        if artifact_identity(&before) != expected_identity {
            return Err(ArtifactCause::IdentityChanged { path: display });
        }
        verify_directory_owner(&display, &before)?;
        restrict(&directory, Mode::from_raw_mode(ARTIFACT_DIRECTORY_MODE))
            .map_err(configured_root_restriction_cause)?;
        let after = inspect_after(&directory).map_err(configured_root_reinspection_cause)?;
        verify_directory(&display, &after, ARTIFACT_DIRECTORY_MODE)?;
        if artifact_identity(&after) != expected_identity {
            return Err(ArtifactCause::IdentityChanged { path: display });
        }
        Ok(Self {
            path,
            directory,
            identity: expected_identity,
            token: Arc::new(RootToken),
            ledger: Mutex::new(BTreeMap::new()),
            setup: Mutex::new(()),
        })
    }

    /// Opens one owned root as the sole artifact-creation authority.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal unless the path names one owner-only directory
    /// owned by the effective user and opened without following a link.
    #[cfg(unix)]
    fn open(path: AbsolutePath) -> Result<Self, ArtifactCause> {
        Self::open_with_inspection(
            path,
            &mut |descriptor, display| verify_cloexec(descriptor, display),
            &mut |descriptor| fstat(descriptor),
        )
    }

    /// Opens one owned root through injectable descriptor inspection seams.
    #[cfg(unix)]
    fn open_with_inspection(
        path: AbsolutePath,
        inspect_flags: &mut dyn FnMut(&OwnedFd, &Path) -> Result<(), ArtifactCause>,
        inspect_root: &mut dyn FnMut(&OwnedFd) -> Result<Stat, Errno>,
    ) -> Result<Self, ArtifactCause> {
        let display = PathBuf::from(path.to_string());
        let directory = open(&display, OWNED_DIRECTORY_OPEN_FLAGS, Mode::empty())
            .map_err(|source| root_open_cause(&display, source))?;
        inspect_flags(&directory, &display)?;
        let stat = inspect_root(&directory).map_err(|source| ArtifactCause::Io {
            operation: "inspect artifact root",
            detail: source.to_string(),
        })?;
        verify_directory(&display, &stat, ARTIFACT_DIRECTORY_MODE)?;
        let identity = artifact_identity(&stat);
        Ok(Self {
            path,
            directory,
            identity,
            token: Arc::new(RootToken),
            ledger: Mutex::new(BTreeMap::new()),
            setup: Mutex::new(()),
        })
    }

    /// Refuses artifact creation on platforms without descriptor-relative
    /// Unix filesystem operations.
    #[cfg(not(unix))]
    fn open(_path: AbsolutePath) -> Result<Self, ArtifactCause> {
        Err(ArtifactCause::UnsupportedPlatform {
            operation: "open artifact root",
        })
    }

    /// Binds cloneable path data to this exact root object.
    #[inline]
    #[must_use]
    fn bind(&self, relative: RepositoryPath) -> OwnedArtifactPath {
        let path = PathBuf::from(self.path.to_string()).join(relative.to_string());
        OwnedArtifactPath {
            root: self.path.clone(),
            root_identity: self.identity,
            root_token: Arc::clone(&self.token),
            relative,
            path,
        }
    }

    /// Whether one path was minted by this exact root-opening lifetime.
    #[inline]
    fn owns(&self, target: &OwnedArtifactPath) -> bool {
        Arc::ptr_eq(&target.root_token, &self.token)
            && target.root_identity == self.identity
            && target.root == self.path
    }

    /// Creates one bound leaf through this root capability.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal before mutation for a foreign root, and rolls
    /// back only entries this call created when later setup fails.
    #[cfg(unix)]
    fn create_new(&self, target: &OwnedArtifactPath) -> Result<File, ArtifactCause> {
        self.prepare_parent(target)?.create_leaf()
    }

    /// Refuses artifact creation off Unix instead of weakening confinement.
    #[cfg(not(unix))]
    fn create_new(&self, _target: &OwnedArtifactPath) -> Result<File, ArtifactCause> {
        Err(ArtifactCause::UnsupportedPlatform {
            operation: "create artifact leaf",
        })
    }

    /// Traverses and binds every parent below this root.
    #[cfg(unix)]
    fn prepare_parent<'root>(
        &'root self,
        target: &'root OwnedArtifactPath,
    ) -> Result<PreparedArtifactParent<'root>, ArtifactCause> {
        let parent_count = target.relative.segments().skip(1).count();
        self.prepare_parent_count(target, parent_count)
    }

    /// Traverses every parent except the final directory created by a child.
    #[cfg(unix)]
    fn prepare_before_child_parent<'root>(
        &'root self,
        target: &'root OwnedArtifactPath,
    ) -> Result<(PreparedArtifactParent<'root>, String), ArtifactCause> {
        let segments = target.relative.segments().collect::<Vec<_>>();
        let Some(child_parent) = segments.iter().rev().nth(1) else {
            return Err(ArtifactCause::Io {
                operation: "bind child-created artifact parent",
                detail: "the generated output has no parent below its owned root".to_owned(),
            });
        };
        let prepared = self.prepare_parent_count(target, segments.len().wrapping_sub(2))?;
        Ok((prepared, child_parent.text().to_owned()))
    }

    /// Traverses and binds an exact number of parents below this root.
    #[cfg(unix)]
    fn prepare_parent_count<'root>(
        &'root self,
        target: &'root OwnedArtifactPath,
        parent_count: usize,
    ) -> Result<PreparedArtifactParent<'root>, ArtifactCause> {
        if !Arc::ptr_eq(&target.root_token, &self.token) || target.root_identity != self.identity {
            return Err(ArtifactCause::ForeignRoot {
                expected: PathBuf::from(self.path.to_string()),
                actual: PathBuf::from(target.root.to_string()),
            });
        }
        let setup = self.setup.lock().map_err(|source| ArtifactCause::Io {
            operation: "lock artifact setup",
            detail: source.to_string(),
        })?;
        self.revalidate_root()?;
        let mut prepared = PreparedArtifactParent::new(self, target, setup);
        for segment in target.relative.segments().take(parent_count) {
            if let Err(primary) = prepared.open_or_create_parent(segment.text()) {
                return Err(prepared.rollback(primary));
            }
        }
        Ok(prepared)
    }

    /// Prepares the exact parent boundary selected by one generated request.
    #[cfg(unix)]
    fn prepare_generated<'root>(
        &'root self,
        target: &'root OwnedArtifactPath,
        parent: GeneratedParent,
    ) -> Result<(PreparedArtifactParent<'root>, Option<String>), ArtifactCause> {
        match parent {
            GeneratedParent::Prepared => {
                let prepared = self.prepare_parent(target)?;
                prepared.verify_generated_leaf_absent()?;
                Ok((prepared, None))
            }
            GeneratedParent::ChildCreated => {
                let (prepared, segment) = self.prepare_before_child_parent(target)?;
                prepared.verify_generated_parent_absent(&segment)?;
                Ok((prepared, Some(segment)))
            }
        }
    }

    /// Revalidates this root descriptor against every defining invariant.
    #[cfg(unix)]
    fn revalidate_root(&self) -> Result<(), ArtifactCause> {
        verify_directory_capability(
            &self.directory,
            self.identity,
            &PathBuf::from(self.path.to_string()),
        )
    }

    /// Pins or revalidates one lexical parent-to-object capability.
    #[cfg(unix)]
    fn pin_parent(
        &self,
        relative: &Path,
        display: &Path,
        descriptor: &OwnedFd,
        identity: ArtifactIdentity,
        created: bool,
    ) -> Result<(), ArtifactCause> {
        self.pin_parent_with_retain(
            relative,
            display,
            descriptor,
            identity,
            created,
            &mut |candidate| candidate.try_clone(),
        )
    }

    /// Pins a parent through an injectable descriptor-retention seam.
    #[cfg(unix)]
    fn pin_parent_with_retain(
        &self,
        relative: &Path,
        display: &Path,
        descriptor: &OwnedFd,
        identity: ArtifactIdentity,
        created: bool,
        retain: &mut dyn FnMut(&OwnedFd) -> io::Result<OwnedFd>,
    ) -> Result<(), ArtifactCause> {
        let mut ledger = self.ledger.lock().map_err(|source| ArtifactCause::Io {
            operation: "lock artifact parent ledger",
            detail: source.to_string(),
        })?;
        let result = match ledger.get(relative) {
            Some(expected) => {
                verify_directory_capability(&expected.directory, expected.identity, display)?;
                if expected.identity == identity {
                    Ok(())
                } else {
                    Err(ArtifactCause::IdentityChanged {
                        path: display.to_path_buf(),
                    })
                }
            }
            None if created => {
                let directory = retain(descriptor).map_err(|source| ArtifactCause::Io {
                    operation: "retain artifact parent",
                    detail: source.to_string(),
                })?;
                verify_cloexec(&directory, display)?;
                ledger.insert(
                    relative.to_path_buf(),
                    ParentCapability {
                        directory,
                        identity,
                    },
                );
                Ok(())
            }
            None => Err(ArtifactCause::UnownedParent {
                path: display.to_path_buf(),
            }),
        };
        drop(ledger);
        result
    }

    /// Forgets a binding only after its exact created directory was removed.
    #[cfg(unix)]
    fn forget_parent(&self, relative: &Path, identity: ArtifactIdentity) -> Result<(), String> {
        let mut ledger = self.ledger.lock().map_err(|source| source.to_string())?;
        if ledger.get(relative).map(|parent| parent.identity) != Some(identity) {
            return Err("the parent ledger identity changed before rollback".to_owned());
        }
        ledger.remove(relative);
        drop(ledger);
        Ok(())
    }
}

/// Adapts one pre-restriction configured-root inspection refusal.
#[cfg(unix)]
fn configured_root_inspection_cause(source: Errno) -> ArtifactCause {
    ArtifactCause::Io {
        operation: "inspect configured artifact root",
        detail: source.to_string(),
    }
}

/// Adapts one configured-root restriction refusal.
#[cfg(unix)]
fn configured_root_restriction_cause(source: Errno) -> ArtifactCause {
    ArtifactCause::Io {
        operation: "restrict configured artifact root",
        detail: source.to_string(),
    }
}

/// Adapts one post-restriction configured-root inspection refusal.
#[cfg(unix)]
fn configured_root_reinspection_cause(source: Errno) -> ArtifactCause {
    ArtifactCause::Io {
        operation: "reinspect configured artifact root",
        detail: source.to_string(),
    }
}

/// One entry created by a still-fallible setup operation.
#[cfg(unix)]
#[derive(Debug)]
struct CreatedArtifactEntry {
    /// The retained parent capability used for descriptor-relative rollback.
    parent: OwnedFd,
    /// The exact object identity of `parent`.
    parent_identity: ArtifactIdentity,
    /// The diagnostic path of `parent`.
    parent_display: PathBuf,
    /// The exact basename created below `parent`.
    name: String,
    /// The canonical relative directory path, empty for a leaf.
    relative: PathBuf,
    /// The diagnostic path of the created entry.
    display: PathBuf,
    /// The identity observed immediately after creation, when available.
    identity: Option<ArtifactIdentity>,
    /// Whether rollback must request directory removal.
    directory: bool,
}

/// One opened and verified parent in the affine traversal chain.
#[cfg(unix)]
#[derive(Debug)]
struct OpenedArtifactParent {
    /// The retained traversal descriptor.
    directory: OwnedFd,
    /// The exact object identity of `directory`.
    identity: ArtifactIdentity,
    /// The diagnostic path of this parent.
    display: PathBuf,
}

/// One just-opened parent awaiting complete capability verification.
#[cfg(unix)]
#[derive(Debug)]
struct ArtifactParentOpening {
    /// The no-follow descriptor returned for the parent.
    directory: OwnedFd,
    /// Whether this transaction created the parent immediately beforehand.
    created: bool,
}

/// One or more rollback refusals, constructive by its head-plus-tail shape.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RollbackRefusals {
    /// The first refusal in deepest-first rollback order.
    head: ArtifactRollbackRefusal,
    /// Remaining refusals in deepest-first rollback order.
    tail: Vec<ArtifactRollbackRefusal>,
}

impl RollbackRefusals {
    /// Starts a non-empty rollback refusal sequence.
    #[cfg(unix)]
    const fn new(head: ArtifactRollbackRefusal) -> Self {
        Self {
            head,
            tail: Vec::new(),
        }
    }

    /// Appends one later refusal without making emptiness representable.
    #[cfg(unix)]
    fn push(&mut self, refusal: ArtifactRollbackRefusal) {
        self.tail.push(refusal);
    }

    /// Every refusal in descriptor-relative rollback order.
    fn iter(&self) -> impl Iterator<Item = &ArtifactRollbackRefusal> {
        iter::once(&self.head).chain(self.tail.iter())
    }
}

/// One affine prepared parent authority.
#[cfg(unix)]
#[derive(Debug)]
struct PreparedArtifactParent<'root> {
    /// The root capability that owns this transaction.
    root: &'root OwnedArtifactRoot,
    /// The root-instance-bound target for this transaction.
    target: &'root OwnedArtifactPath,
    /// The retained descriptor chain below the root.
    parents: Vec<OpenedArtifactParent>,
    /// Entries created while setup can still fail.
    created: Vec<CreatedArtifactEntry>,
    /// The canonical relative path of the current parent.
    relative_parent: PathBuf,
    /// The diagnostic path of the current parent.
    display_parent: PathBuf,
    /// The final create-new basename.
    leaf: String,
    /// The invocation-local setup exclusion retained until success or rollback.
    _setup: MutexGuard<'root, ()>,
}

/// One parent transaction committed only after its exact child started.
#[cfg(unix)]
#[derive(Debug)]
struct StartedGeneratedParent<'root> {
    /// The retained descriptor chain and setup exclusion.
    prepared: PreparedArtifactParent<'root>,
    /// The final parent segment the child, rather than setup, must create.
    child_parent: Option<String>,
}

/// One descriptor snapshot that generated-artifact finalization must retain.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GeneratedArtifactSnapshot {
    /// The exact opened filesystem object.
    identity: ArtifactIdentity,
    /// The exact nonnegative artifact size.
    total_bytes: u64,
}

/// Descriptor operations required to prove one generated artifact.
#[cfg(unix)]
trait GeneratedArtifactOperations {
    /// Revalidates the retained root and current parent authorities.
    fn revalidate(&mut self, prepared: &PreparedArtifactParent<'_>) -> Result<(), ArtifactCause>;

    /// Inspects the generated leaf without following it.
    fn inspect_leaf(&mut self, parent: BorrowedFd<'_>, leaf: &str) -> Result<Stat, Errno>;

    /// Opens the generated leaf without following it.
    fn open_leaf(&mut self, parent: BorrowedFd<'_>, leaf: &str) -> Result<OwnedFd, Errno>;

    /// Verifies descriptor close-on-exec narrowing.
    fn verify_flags(&mut self, descriptor: &dyn AsFd, path: &Path) -> Result<(), ArtifactCause>;

    /// Inspects one retained generated descriptor.
    fn inspect_descriptor(&mut self, descriptor: &dyn AsFd) -> Result<Stat, Errno>;

    /// Rewinds before the retained-reader transition.
    fn rewind_initial(&mut self, file: &mut File) -> io::Result<()>;

    /// Rewinds after final verification.
    fn rewind_final(&mut self, file: &mut File) -> io::Result<()>;
}

/// Production descriptor operations for generated artifacts.
#[cfg(unix)]
struct SystemGeneratedArtifactOperations;

#[cfg(unix)]
impl GeneratedArtifactOperations for SystemGeneratedArtifactOperations {
    fn revalidate(&mut self, prepared: &PreparedArtifactParent<'_>) -> Result<(), ArtifactCause> {
        prepared.revalidate_authorities()
    }

    fn inspect_leaf(&mut self, parent: BorrowedFd<'_>, leaf: &str) -> Result<Stat, Errno> {
        statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW)
    }

    fn open_leaf(&mut self, parent: BorrowedFd<'_>, leaf: &str) -> Result<OwnedFd, Errno> {
        openat(
            parent,
            leaf,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }

    fn verify_flags(&mut self, descriptor: &dyn AsFd, path: &Path) -> Result<(), ArtifactCause> {
        verify_cloexec(descriptor, path)
    }

    fn inspect_descriptor(&mut self, descriptor: &dyn AsFd) -> Result<Stat, Errno> {
        fstat(descriptor)
    }

    fn rewind_initial(&mut self, file: &mut File) -> io::Result<()> {
        file.rewind()
    }

    fn rewind_final(&mut self, file: &mut File) -> io::Result<()> {
        file.rewind()
    }
}

#[cfg(unix)]
impl<'root> PreparedArtifactParent<'root> {
    /// Starts traversal from the retained root descriptor.
    fn new(
        root: &'root OwnedArtifactRoot,
        target: &'root OwnedArtifactPath,
        setup: MutexGuard<'root, ()>,
    ) -> Self {
        Self {
            root,
            target,
            parents: Vec::new(),
            created: Vec::new(),
            relative_parent: PathBuf::new(),
            display_parent: PathBuf::from(root.path.to_string()),
            leaf: target.relative.last_segment().text().to_owned(),
            _setup: setup,
        }
    }

    /// The descriptor that owns the next component lookup.
    fn current_parent(&self) -> BorrowedFd<'_> {
        self.parents.last().map_or_else(
            || self.root.directory.as_fd(),
            |parent| parent.directory.as_fd(),
        )
    }

    /// Clones the rollback parent through an injectable retention seam.
    fn retain_current_parent_with(
        &self,
        retain: &mut dyn FnMut(BorrowedFd<'_>) -> io::Result<OwnedFd>,
    ) -> Result<(OwnedFd, ArtifactIdentity, PathBuf), ArtifactCause> {
        let directory = retain(self.current_parent()).map_err(|source| ArtifactCause::Io {
            operation: "retain artifact rollback parent",
            detail: source.to_string(),
        })?;
        let (identity, display) = self.parents.last().map_or_else(
            || {
                (
                    self.root.identity,
                    PathBuf::from(self.root.path.to_string()),
                )
            },
            |parent| (parent.identity, parent.display.clone()),
        );
        Ok((directory, identity, display))
    }

    /// Revalidates root and current parent immediately before mutation.
    fn revalidate_authorities(&self) -> Result<(), ArtifactCause> {
        self.root.revalidate_root()?;
        if let Some(parent) = self.parents.last() {
            verify_directory_capability(&parent.directory, parent.identity, &parent.display)?;
        }
        Ok(())
    }

    /// Verifies that a child-generated leaf is absent before spawn.
    fn verify_generated_leaf_absent(&self) -> Result<(), ArtifactCause> {
        self.verify_generated_leaf_absent_with(&mut SystemGeneratedArtifactOperations)
    }

    /// Verifies generated-leaf absence through injectable descriptor operations.
    fn verify_generated_leaf_absent_with(
        &self,
        operations: &mut dyn GeneratedArtifactOperations,
    ) -> Result<(), ArtifactCause> {
        let leaf = self.leaf.clone();
        let display = self.display_parent.join(&leaf);
        if let Err(primary) = operations.revalidate(self) {
            return Err(self.rollback(primary));
        }
        let absent = match operations.inspect_leaf(self.current_parent(), &leaf) {
            Err(Errno::NOENT) => Ok(()),
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
                Err(ArtifactCause::Symlink { path: display })
            }
            Ok(_stat) => Err(ArtifactCause::Existing { path: display }),
            Err(source) => Err(ArtifactCause::Io {
                operation: "inspect generated artifact leaf",
                detail: source.to_string(),
            }),
        };
        if let Err(primary) = absent {
            return Err(self.rollback(primary));
        }
        Ok(())
    }

    /// Verifies that the final parent delegated to the child is absent.
    fn verify_generated_parent_absent(&self, segment: &str) -> Result<(), ArtifactCause> {
        self.verify_generated_parent_absent_with(segment, &mut |parent, child, flags| {
            statat(parent, child, flags)
        })
    }

    /// Verifies delegated-parent absence through an injectable inspection.
    fn verify_generated_parent_absent_with(
        &self,
        segment: &str,
        inspect: &mut dyn FnMut(BorrowedFd<'_>, &str, AtFlags) -> Result<Stat, Errno>,
    ) -> Result<(), ArtifactCause> {
        if let Err(primary) = self.revalidate_authorities() {
            return Err(self.rollback(primary));
        }
        let display = self.display_parent.join(segment);
        let absent = match inspect(self.current_parent(), segment, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => Ok(()),
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
                Err(ArtifactCause::Symlink { path: display })
            }
            Ok(_stat) => Err(ArtifactCause::Existing { path: display }),
            Err(source) => Err(ArtifactCause::Io {
                operation: "inspect child-created artifact parent",
                detail: source.to_string(),
            }),
        };
        if let Err(primary) = absent {
            return Err(self.rollback(primary));
        }
        Ok(())
    }

    /// Opens and pins the exact final parent created by a completed child.
    fn open_generated_parent(&mut self, segment: &str) -> Result<(), ArtifactCause> {
        self.open_generated_parent_with_operations(
            segment,
            &mut |parent, child, flags| openat(parent, child, flags, Mode::empty()),
            &mut |descriptor| fstat(descriptor),
        )
    }

    /// Opens a delegated parent through injectable descriptor operations.
    fn open_generated_parent_with_operations(
        &mut self,
        segment: &str,
        open_parent: &mut dyn FnMut(BorrowedFd<'_>, &str, OFlags) -> Result<OwnedFd, Errno>,
        inspect: &mut dyn FnMut(&OwnedFd) -> Result<Stat, Errno>,
    ) -> Result<(), ArtifactCause> {
        self.revalidate_authorities()?;
        self.relative_parent.push(segment);
        self.display_parent.push(segment);
        let descriptor = open_parent(self.current_parent(), segment, OWNED_DIRECTORY_OPEN_FLAGS)
            .map_err(|source| {
                component_open_cause(
                    self.current_parent(),
                    segment,
                    &self.display_parent,
                    "open child-created artifact parent",
                    ArtifactComponent::Parent,
                    source,
                )
            })?;
        verify_cloexec(&descriptor, &self.display_parent)?;
        let stat = inspect(&descriptor).map_err(|source| ArtifactCause::Io {
            operation: "inspect child-created artifact parent",
            detail: source.to_string(),
        })?;
        let identity = artifact_identity(&stat);
        verify_directory(&self.display_parent, &stat, ARTIFACT_DIRECTORY_MODE)?;
        self.root.pin_parent(
            &self.relative_parent,
            &self.display_parent,
            &descriptor,
            identity,
            true,
        )?;
        self.parents.push(OpenedArtifactParent {
            directory: descriptor,
            identity,
            display: self.display_parent.clone(),
        });
        Ok(())
    }

    /// Commits setup residue only after the exact generated child started.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "direct setup seam is test-only")
    )]
    fn commit_started(self) -> StartedGeneratedParent<'root> {
        self.commit_started_with_child_parent(None)
    }

    /// Commits setup while retaining one parent the child must create.
    fn commit_started_with_child_parent(
        mut self,
        child_parent: Option<String>,
    ) -> StartedGeneratedParent<'root> {
        self.created.clear();
        StartedGeneratedParent {
            prepared: self,
            child_parent,
        }
    }

    /// Opens one generated leaf through injectable descriptor operations.
    fn open_generated_leaf_with(
        &self,
        operations: &mut dyn GeneratedArtifactOperations,
    ) -> Result<(File, GeneratedArtifactSnapshot), ArtifactCause> {
        let leaf = &self.leaf;
        let display = self.display_parent.join(leaf);
        operations.revalidate(self)?;
        let prior = operations
            .inspect_leaf(self.current_parent(), leaf)
            .map_err(|source| ArtifactCause::Io {
                operation: "inspect generated artifact leaf",
                detail: source.to_string(),
            })?;
        let kind = FileType::from_raw_mode(prior.st_mode);
        if kind == FileType::Symlink {
            return Err(ArtifactCause::Symlink { path: display });
        }
        if kind != FileType::RegularFile {
            return Err(ArtifactCause::WrongType {
                path: display,
                expected: "regular file",
                actual: artifact_kind(kind),
            });
        }
        let descriptor = operations
            .open_leaf(self.current_parent(), leaf)
            .map_err(|source| {
                generated_leaf_open_cause(self.current_parent(), leaf, &display, source)
            })?;
        operations.verify_flags(&descriptor, &display)?;
        let stat = operations
            .inspect_descriptor(&descriptor)
            .map_err(|source| ArtifactCause::Io {
                operation: "inspect generated artifact descriptor",
                detail: source.to_string(),
            })?;
        let identity = artifact_identity(&stat);
        verify_leaf(&display, &stat, identity)?;
        let total_bytes = generated_artifact_size(&display, &stat)?;
        Ok((
            File::from(descriptor),
            GeneratedArtifactSnapshot {
                identity,
                total_bytes,
            },
        ))
    }

    /// Opens an optional generated leaf through injectable descriptor operations.
    fn open_optional_generated_leaf_with(
        &self,
        operations: &mut dyn GeneratedArtifactOperations,
    ) -> Result<Option<(File, GeneratedArtifactSnapshot)>, ArtifactCause> {
        let leaf = &self.leaf;
        operations.revalidate(self)?;
        match operations.inspect_leaf(self.current_parent(), leaf) {
            Err(Errno::NOENT) => Ok(None),
            Ok(_stat) => self.open_generated_leaf_with(operations).map(Some),
            Err(source) => Err(ArtifactCause::Io {
                operation: "inspect generated artifact leaf",
                detail: source.to_string(),
            }),
        }
    }

    /// Opens or creates one no-follow parent and binds its stable identity.
    fn open_or_create_parent(&mut self, segment: &str) -> Result<(), ArtifactCause> {
        self.open_or_create_parent_with_transition(segment, &mut |_| {})
    }

    /// Runs one deterministic transition after `mkdirat` and before `openat`.
    ///
    /// Production passes a no-op. Tests use the transition to prove that a
    /// completed same-UID namespace replacement is refused before the
    /// replacement is chmodded or admitted to the capability ledger. The
    /// supported production contract still requires same-UID namespace
    /// quiescence for the entire transaction; this transition does not claim
    /// to defeat a continuously racing renamer.
    fn open_or_create_parent_with_transition(
        &mut self,
        segment: &str,
        after_mkdir: &mut dyn FnMut(&Path),
    ) -> Result<(), ArtifactCause> {
        self.relative_parent.push(segment);
        self.display_parent.push(segment);
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let opening = match openat(self.current_parent(), segment, flags, Mode::empty()) {
            Ok(directory) => ArtifactParentOpening {
                directory,
                created: false,
            },
            Err(Errno::NOENT) => self.create_missing_parent(segment, flags, after_mkdir)?,
            Err(source) => {
                return Err(component_open_cause(
                    self.current_parent(),
                    segment,
                    &self.display_parent,
                    "open artifact parent",
                    ArtifactComponent::Parent,
                    source,
                ));
            }
        };
        self.verify_and_pin_parent(opening)
    }

    /// Creates one missing parent and opens the object created by this call.
    fn create_missing_parent(
        &mut self,
        segment: &str,
        flags: OFlags,
        after_mkdir: &mut dyn FnMut(&Path),
    ) -> Result<ArtifactParentOpening, ArtifactCause> {
        self.create_missing_parent_with_operations(
            segment,
            flags,
            after_mkdir,
            &mut |descriptor| descriptor.try_clone_to_owned(),
            &mut |parent, child_segment, mode| mkdirat(parent, child_segment, mode),
            &mut |parent, child_segment, lookup_flags| statat(parent, child_segment, lookup_flags),
        )
    }

    /// Creates a parent through injectable fallible filesystem operations.
    fn create_missing_parent_with_operations(
        &mut self,
        segment: &str,
        flags: OFlags,
        after_mkdir: &mut dyn FnMut(&Path),
        retain: &mut dyn FnMut(BorrowedFd<'_>) -> io::Result<OwnedFd>,
        create: &mut dyn FnMut(BorrowedFd<'_>, &str, Mode) -> Result<(), Errno>,
        inspect: &mut dyn FnMut(BorrowedFd<'_>, &str, AtFlags) -> Result<Stat, Errno>,
    ) -> Result<ArtifactParentOpening, ArtifactCause> {
        self.revalidate_authorities()?;
        let (rollback_parent, parent_identity, parent_display) =
            self.retain_current_parent_with(retain)?;
        let created = match create(
            self.current_parent(),
            segment,
            Mode::from_raw_mode(ARTIFACT_DIRECTORY_MODE),
        ) {
            Ok(()) => {
                self.created.push(CreatedArtifactEntry {
                    parent: rollback_parent,
                    parent_identity,
                    parent_display,
                    name: segment.to_owned(),
                    relative: self.relative_parent.clone(),
                    display: self.display_parent.clone(),
                    identity: None,
                    directory: true,
                });
                let stat = inspect(self.current_parent(), segment, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(|source| ArtifactCause::Io {
                        operation: "identify created artifact parent",
                        detail: source.to_string(),
                    })?;
                self.created.last_mut().into_iter().for_each(|entry| {
                    entry.identity = Some(artifact_identity(&stat));
                });
                verify_directory_owner(&self.display_parent, &stat)?;
                after_mkdir(&self.display_parent);
                true
            }
            Err(Errno::EXIST) => false,
            Err(source) => {
                return Err(ArtifactCause::Io {
                    operation: "create artifact parent",
                    detail: source.to_string(),
                });
            }
        };
        let directory =
            openat(self.current_parent(), segment, flags, Mode::empty()).map_err(|source| {
                component_open_cause(
                    self.current_parent(),
                    segment,
                    &self.display_parent,
                    "open created artifact parent",
                    ArtifactComponent::Parent,
                    source,
                )
            })?;
        Ok(ArtifactParentOpening { directory, created })
    }

    /// Verifies and pins one opened parent before extending traversal.
    fn verify_and_pin_parent(
        &mut self,
        opening: ArtifactParentOpening,
    ) -> Result<(), ArtifactCause> {
        self.verify_and_pin_parent_with_operations(
            opening,
            &mut |descriptor| fstat(descriptor),
            &mut |descriptor, mode| fchmod(descriptor, mode),
            &mut |descriptor| fstat(descriptor),
        )
    }

    /// Verifies a parent through injectable descriptor operations.
    fn verify_and_pin_parent_with_operations(
        &mut self,
        opening: ArtifactParentOpening,
        inspect_before: &mut dyn FnMut(&OwnedFd) -> Result<Stat, Errno>,
        restrict: &mut dyn FnMut(&OwnedFd, Mode) -> Result<(), Errno>,
        inspect_after: &mut dyn FnMut(&OwnedFd) -> Result<Stat, Errno>,
    ) -> Result<(), ArtifactCause> {
        let ArtifactParentOpening { directory, created } = opening;
        let descriptor = directory;
        verify_cloexec(&descriptor, &self.display_parent)?;
        let before = inspect_before(&descriptor).map_err(|source| ArtifactCause::Io {
            operation: "inspect artifact parent",
            detail: source.to_string(),
        })?;
        let identity = artifact_identity(&before);
        verify_directory_owner(&self.display_parent, &before)?;
        if created {
            let expected = self.created.last().and_then(|entry| entry.identity);
            if expected != Some(identity) {
                return Err(ArtifactCause::IdentityChanged {
                    path: self.display_parent.clone(),
                });
            }
            self.revalidate_authorities()?;
            restrict(&descriptor, Mode::from_raw_mode(ARTIFACT_DIRECTORY_MODE)).map_err(
                |source| ArtifactCause::Io {
                    operation: "restrict artifact parent",
                    detail: source.to_string(),
                },
            )?;
        } else {
            self.root.pin_parent(
                &self.relative_parent,
                &self.display_parent,
                &descriptor,
                identity,
                false,
            )?;
        }
        let after = inspect_after(&descriptor).map_err(|source| ArtifactCause::Io {
            operation: "reinspect artifact parent",
            detail: source.to_string(),
        })?;
        verify_directory(&self.display_parent, &after, ARTIFACT_DIRECTORY_MODE)?;
        if artifact_identity(&after) != identity {
            return Err(ArtifactCause::IdentityChanged {
                path: self.display_parent.clone(),
            });
        }
        if created {
            self.root.pin_parent(
                &self.relative_parent,
                &self.display_parent,
                &descriptor,
                identity,
                true,
            )?;
        }
        self.parents.push(OpenedArtifactParent {
            directory: descriptor,
            identity,
            display: self.display_parent.clone(),
        });
        Ok(())
    }

    /// Creates and verifies the exact create-new leaf through the held parent.
    fn create_leaf(self) -> Result<File, ArtifactCause> {
        self.create_leaf_with_transition(&mut |_| {})
    }

    /// Runs one deterministic transition after leaf creation and before proof.
    ///
    /// Production passes a no-op. Tests use the transition to make a created
    /// leaf's link count invalid and prove the real setup path rolls back.
    fn create_leaf_with_transition(
        self,
        after_create: &mut dyn FnMut(&Path),
    ) -> Result<File, ArtifactCause> {
        self.create_leaf_with_operations(
            &mut |_| {},
            after_create,
            &mut |descriptor| descriptor.try_clone_to_owned(),
            &mut |descriptor| fstat(descriptor),
            &mut |descriptor, mode| fchmod(descriptor, mode),
            &mut |descriptor| fstat(descriptor),
        )
    }

    /// Creates a leaf through injectable fallible descriptor operations.
    fn create_leaf_with_operations(
        mut self,
        after_open: &mut dyn FnMut(&Path),
        after_create: &mut dyn FnMut(&Path),
        retain: &mut dyn FnMut(BorrowedFd<'_>) -> io::Result<OwnedFd>,
        inspect_before: &mut dyn FnMut(&OwnedFd) -> Result<Stat, Errno>,
        restrict: &mut dyn FnMut(&OwnedFd, Mode) -> Result<(), Errno>,
        inspect_after: &mut dyn FnMut(&OwnedFd) -> Result<Stat, Errno>,
    ) -> Result<File, ArtifactCause> {
        let leaf = self.leaf.clone();
        let display = self.display_parent.join(&leaf);
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        if let Err(primary) = self.revalidate_authorities() {
            return Err(self.rollback(primary));
        }
        let (rollback_parent, parent_identity, parent_display) =
            match self.retain_current_parent_with(retain) {
                Ok(parent) => parent,
                Err(primary) => return Err(self.rollback(primary)),
            };
        let descriptor = match openat(
            self.current_parent(),
            &leaf,
            flags,
            Mode::from_raw_mode(ARTIFACT_FILE_MODE),
        ) {
            Ok(descriptor) => descriptor,
            Err(source) => {
                let primary = component_open_cause(
                    self.current_parent(),
                    &leaf,
                    &display,
                    "create artifact leaf",
                    ArtifactComponent::Leaf,
                    source,
                );
                return Err(self.rollback(primary));
            }
        };
        self.created.push(CreatedArtifactEntry {
            parent: rollback_parent,
            parent_identity,
            parent_display,
            name: leaf,
            relative: self.target.relative.to_string().into(),
            display: display.clone(),
            identity: None,
            directory: false,
        });
        after_open(&display);
        let before = match inspect_before(&descriptor) {
            Ok(stat) => stat,
            Err(source) => {
                return Err(self.rollback(ArtifactCause::Io {
                    operation: "inspect artifact leaf",
                    detail: source.to_string(),
                }));
            }
        };
        let identity = artifact_identity(&before);
        self.created.last_mut().into_iter().for_each(|entry| {
            entry.identity = Some(identity);
        });
        if let Err(primary) = self.revalidate_authorities() {
            return Err(self.rollback(primary));
        }
        if let Err(source) = restrict(&descriptor, Mode::from_raw_mode(ARTIFACT_FILE_MODE)) {
            return Err(self.rollback(ArtifactCause::Io {
                operation: "restrict artifact leaf",
                detail: source.to_string(),
            }));
        }
        after_create(&display);
        let after = match inspect_after(&descriptor) {
            Ok(stat) => stat,
            Err(source) => {
                return Err(self.rollback(ArtifactCause::Io {
                    operation: "reinspect artifact leaf",
                    detail: source.to_string(),
                }));
            }
        };
        if let Err(primary) = verify_leaf(&display, &after, identity) {
            return Err(self.rollback(primary));
        }
        if let Err(primary) = verify_cloexec(&descriptor, &display) {
            return Err(self.rollback(primary));
        }
        self.created.clear();
        Ok(File::from(descriptor))
    }

    /// Rolls back only still-identical entries created by this setup call.
    ///
    /// Invocation teardown must quiesce same-UID pathname actors first:
    /// `statat` plus `unlinkat` detects a completed swap but is not an atomic
    /// defense against an actor renaming continuously between those calls.
    fn rollback(&self, primary: ArtifactCause) -> ArtifactCause {
        match self.rollback_refusals() {
            None => primary,
            Some(RollbackRefusals { head, tail }) => ArtifactCause::Rollback {
                primary: Box::new(primary),
                first_refusal: head,
                additional_refusals: tail,
            },
        }
    }

    /// Attempts every descriptor-relative rollback and retains only refusals.
    fn rollback_refusals(&self) -> Option<RollbackRefusals> {
        let mut refusals = None;
        for entry in self.created.iter().rev() {
            if let Err(refusal) = self.rollback_entry(entry) {
                push_rollback_refusal(&mut refusals, refusal);
            }
        }
        refusals
    }

    /// Removes one still-identical created entry through its retained parent.
    fn rollback_entry(&self, entry: &CreatedArtifactEntry) -> Result<(), ArtifactRollbackRefusal> {
        self.rollback_entry_with_transition(entry, &mut || {})
    }

    /// Revalidates rollback after an injectable completed namespace transition.
    fn rollback_entry_with_transition(
        &self,
        entry: &CreatedArtifactEntry,
        after_inspect: &mut dyn FnMut(),
    ) -> Result<(), ArtifactRollbackRefusal> {
        self.revalidate_rollback_parent(entry)?;
        let expected = entry.identity.ok_or_else(|| ArtifactRollbackRefusal {
            operation: "identify created artifact entry",
            path: entry.display.clone(),
            detail: "the created entry was never opened and verified".to_owned(),
        })?;
        let observed = statat(&entry.parent, &entry.name, AtFlags::SYMLINK_NOFOLLOW)
            .map(|stat| artifact_identity(&stat))
            .map_err(|source| ArtifactRollbackRefusal {
                operation: "inspect created artifact entry",
                path: entry.display.clone(),
                detail: source.to_string(),
            })?;
        if observed != expected {
            return Err(ArtifactRollbackRefusal {
                operation: "match created artifact entry",
                path: entry.display.clone(),
                detail: "the entry identity changed before rollback".to_owned(),
            });
        }
        after_inspect();
        self.revalidate_rollback_parent(entry)?;
        let flags = if entry.directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        unlinkat(&entry.parent, &entry.name, flags).map_err(|source| ArtifactRollbackRefusal {
            operation: if entry.directory {
                "remove created artifact parent"
            } else {
                "remove created artifact leaf"
            },
            path: entry.display.clone(),
            detail: source.to_string(),
        })?;
        if entry.directory {
            self.root
                .forget_parent(&entry.relative, expected)
                .map_err(|detail| ArtifactRollbackRefusal {
                    operation: "forget removed artifact parent",
                    path: entry.display.clone(),
                    detail,
                })?;
        }
        Ok(())
    }

    /// Revalidates root and one rollback parent immediately before mutation.
    fn revalidate_rollback_parent(
        &self,
        entry: &CreatedArtifactEntry,
    ) -> Result<(), ArtifactRollbackRefusal> {
        self.root
            .revalidate_root()
            .and_then(|()| {
                verify_directory_capability(
                    &entry.parent,
                    entry.parent_identity,
                    &entry.parent_display,
                )
            })
            .map_err(|source| ArtifactRollbackRefusal {
                operation: "revalidate artifact rollback authority",
                path: entry.parent_display.clone(),
                detail: source.to_string(),
            })
    }
}

#[cfg(unix)]
impl StartedGeneratedParent<'_> {
    /// Opens the required child-created parent before a complete leaf.
    fn open_child_parent(&mut self) -> Result<(), ArtifactCause> {
        let Some(segment) = self.child_parent.take() else {
            return Ok(());
        };
        self.prepared.open_generated_parent(&segment)
    }

    /// Opens an optional child-created parent after cancellation.
    fn open_optional_child_parent(&mut self) -> Result<bool, ArtifactCause> {
        self.open_optional_child_parent_with(&mut |parent, child, flags| {
            statat(parent, child, flags)
        })
    }

    /// Opens an optional delegated parent through injectable inspection.
    fn open_optional_child_parent_with(
        &mut self,
        inspect: &mut dyn FnMut(BorrowedFd<'_>, &str, AtFlags) -> Result<Stat, Errno>,
    ) -> Result<bool, ArtifactCause> {
        let Some(segment) = self.child_parent.take() else {
            return Ok(true);
        };
        self.prepared.revalidate_authorities()?;
        match inspect(
            self.prepared.current_parent(),
            &segment,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Err(Errno::NOENT) => Ok(false),
            Ok(_stat) => self.prepared.open_generated_parent(&segment).map(|()| true),
            Err(source) => Err(ArtifactCause::Io {
                operation: "inspect optional child-created artifact parent",
                detail: source.to_string(),
            }),
        }
    }
}

/// Adds one refusal while preserving the sequence's non-empty shape.
#[cfg(unix)]
fn push_rollback_refusal(
    refusals: &mut Option<RollbackRefusals>,
    refusal: ArtifactRollbackRefusal,
) {
    match refusals {
        Some(existing) => existing.push(refusal),
        None => *refusals = Some(RollbackRefusals::new(refusal)),
    }
}

/// One artifact path constructively confined beneath an owned root.
///
/// The root's disjointness from the repository is validated by the
/// adapter topology. This carrier preserves that root together with a
/// canonical relative path, whose type excludes empty, absolute,
/// current-directory, and parent-directory components.
#[derive(Debug, Clone)]
pub struct OwnedArtifactPath {
    /// The invocation-owned output root.
    root: AbsolutePath,
    /// The exact root object that minted this path.
    root_identity: ArtifactIdentity,
    /// The unforgeable root-opening lifetime that minted this path.
    root_token: Arc<RootToken>,
    /// The canonical non-empty path beneath the owned root.
    relative: RepositoryPath,
    /// The joined filesystem path derived by the constructor.
    path: PathBuf,
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the default inequality is exactly the negation of root-instance equality"
)]
impl PartialEq for OwnedArtifactPath {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.root_token, &other.root_token)
            && self.root_identity == other.root_identity
            && self.root == other.root
            && self.relative == other.relative
            && self.path == other.path
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the marker methods add no behavior to the root-instance equality proof"
)]
impl Eq for OwnedArtifactPath {}

impl OwnedArtifactPath {
    /// The invocation-owned output root.
    #[inline]
    #[must_use]
    pub const fn root(&self) -> &AbsolutePath {
        &self.root
    }

    /// The canonical relative path beneath the owned root.
    #[inline]
    #[must_use]
    pub const fn relative(&self) -> &RepositoryPath {
        &self.relative
    }

    /// The derived filesystem path beneath the owned root.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Converts one open descriptor's metadata to its stable object identity.
#[cfg(unix)]
fn artifact_identity(stat: &Stat) -> ArtifactIdentity {
    ArtifactIdentity {
        device_major: major(stat.st_dev),
        device_minor: minor(stat.st_dev),
        inode: stat.st_ino,
        owner: stat.st_uid,
    }
}

/// The permission bits from one descriptor snapshot.
#[cfg(unix)]
const fn artifact_mode(stat: &Stat) -> RawMode {
    Mode::from_raw_mode(stat.st_mode).as_raw_mode()
}

/// Converts one target-dependent artifact integer without loss.
#[cfg(unix)]
#[expect(
    clippy::expect_used,
    reason = "artifact metadata conversions are bounded by the native Unix integer widths"
)]
fn artifact_integer<Target, Source>(value: Source, message: &str) -> Target
where
    Target: TryFrom<Source>,
    <Target as TryFrom<Source>>::Error: fmt::Debug,
{
    Target::try_from(value).expect(message)
}

/// Converts native permission bits to their stable diagnostic representation.
#[cfg(unix)]
pub(crate) fn artifact_mode_value(mode: RawMode) -> u32 {
    artifact_integer(mode, "native Unix permission bits must fit u32")
}

/// The link count from one descriptor snapshot.
#[cfg(unix)]
fn artifact_link_count(stat: &Stat) -> u64 {
    artifact_integer(
        stat.st_nlink,
        "native Unix link counts must be non-negative",
    )
}

/// The filesystem kind named by one descriptor snapshot.
#[cfg(unix)]
const fn artifact_kind(kind: FileType) -> &'static str {
    match kind {
        FileType::RegularFile => "regular file",
        FileType::Directory => "directory",
        FileType::Symlink => "symbolic link",
        FileType::Fifo => "FIFO",
        FileType::Socket => "socket",
        FileType::CharacterDevice => "character device",
        FileType::BlockDevice => "block device",
        FileType::Unknown => "unknown filesystem object",
    }
}

/// Converts one descriptor-reported artifact size to its bounded domain.
#[cfg(unix)]
fn generated_artifact_size(path: &Path, stat: &Stat) -> Result<u64, ArtifactCause> {
    u64::try_from(stat.st_size).map_err(|source| ArtifactCause::Io {
        operation: "measure generated artifact",
        detail: format!("{}: {source}", path.display()),
    })
}

/// Verifies one opened directory's kind and effective owner.
#[cfg(unix)]
fn verify_directory_owner(path: &Path, stat: &Stat) -> Result<(), ArtifactCause> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(ArtifactCause::NotDirectory {
            path: path.to_path_buf(),
        });
    }
    verify_owner(path, stat.st_uid, geteuid().as_raw())
}

/// Verifies one opened directory's complete owner-only contract.
#[cfg(unix)]
fn verify_directory(path: &Path, stat: &Stat, mode: RawMode) -> Result<(), ArtifactCause> {
    verify_directory_owner(path, stat)?;
    verify_mode(path, artifact_mode(stat), mode)
}

/// Revalidates one retained directory capability without pathname reopening.
#[cfg(unix)]
fn verify_directory_capability(
    directory: &OwnedFd,
    expected_identity: ArtifactIdentity,
    path: &Path,
) -> Result<(), ArtifactCause> {
    verify_directory_capability_with_inspection(
        directory,
        expected_identity,
        path,
        &mut |descriptor| fstat(descriptor),
    )
}

/// Revalidates one retained directory through injectable inspection.
#[cfg(unix)]
fn verify_directory_capability_with_inspection(
    directory: &OwnedFd,
    expected_identity: ArtifactIdentity,
    path: &Path,
    inspect: &mut dyn FnMut(&OwnedFd) -> Result<Stat, Errno>,
) -> Result<(), ArtifactCause> {
    verify_cloexec(directory, path)?;
    let stat = inspect(directory).map_err(|source| ArtifactCause::Io {
        operation: "reinspect artifact directory capability",
        detail: source.to_string(),
    })?;
    verify_directory(path, &stat, ARTIFACT_DIRECTORY_MODE)?;
    if artifact_identity(&stat) == expected_identity {
        Ok(())
    } else {
        Err(ArtifactCause::IdentityChanged {
            path: path.to_path_buf(),
        })
    }
}

/// Verifies one created leaf without reopening its diagnostic pathname.
#[cfg(unix)]
fn verify_leaf(
    path: &Path,
    stat: &Stat,
    expected_identity: ArtifactIdentity,
) -> Result<(), ArtifactCause> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(ArtifactCause::WrongType {
            path: path.to_path_buf(),
            expected: "regular file",
            actual: artifact_kind(FileType::from_raw_mode(stat.st_mode)),
        });
    }
    verify_owner(path, stat.st_uid, geteuid().as_raw())?;
    verify_mode(path, artifact_mode(stat), ARTIFACT_FILE_MODE)?;
    verify_link_count(path, artifact_link_count(stat), 1)?;
    if artifact_identity(stat) != expected_identity {
        return Err(ArtifactCause::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

/// Verifies one descriptor has close-on-exec authority narrowing.
#[cfg(unix)]
fn verify_cloexec(descriptor: &dyn AsFd, path: &Path) -> Result<(), ArtifactCause> {
    verify_cloexec_with_inspection(descriptor, path, &mut |candidate| fcntl_getfd(candidate))
}

/// Verifies close-on-exec through injectable flag inspection.
#[cfg(unix)]
fn verify_cloexec_with_inspection(
    descriptor: &dyn AsFd,
    path: &Path,
    inspect: &mut dyn FnMut(&dyn AsFd) -> Result<FdFlags, Errno>,
) -> Result<(), ArtifactCause> {
    let flags = inspect(descriptor).map_err(|source| ArtifactCause::Io {
        operation: "inspect artifact descriptor flags",
        detail: source.to_string(),
    })?;
    if flags.contains(FdFlags::CLOEXEC) {
        Ok(())
    } else {
        Err(ArtifactCause::MissingCloseOnExec {
            path: path.to_path_buf(),
        })
    }
}

/// Verifies the effective-user owner expected by the capability.
#[cfg(unix)]
fn verify_owner(path: &Path, actual: u32, expected: u32) -> Result<(), ArtifactCause> {
    if actual == expected {
        Ok(())
    } else {
        Err(ArtifactCause::WrongOwner {
            path: path.to_path_buf(),
            expected,
            actual,
        })
    }
}

/// Verifies one exact owner-only permission mode.
#[cfg(unix)]
fn verify_mode(path: &Path, actual: RawMode, expected: RawMode) -> Result<(), ArtifactCause> {
    if actual == expected {
        Ok(())
    } else {
        Err(ArtifactCause::WrongMode {
            path: path.to_path_buf(),
            expected: artifact_mode_value(expected),
            actual: artifact_mode_value(actual),
        })
    }
}

/// Verifies the exact link count required by one retained artifact identity.
#[cfg(unix)]
fn verify_link_count(path: &Path, actual: u64, expected: u64) -> Result<(), ArtifactCause> {
    if actual == expected {
        Ok(())
    } else {
        Err(ArtifactCause::WrongLinkCount {
            path: path.to_path_buf(),
            expected,
            actual,
        })
    }
}

/// Classifies a root open refusal without using the diagnostic lookup as
/// authority.
#[cfg(unix)]
fn root_open_cause(path: &Path, source: Errno) -> ArtifactCause {
    match lstat(path) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
            ArtifactCause::Symlink {
                path: path.to_path_buf(),
            }
        }
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) != FileType::Directory => {
            ArtifactCause::NotDirectory {
                path: path.to_path_buf(),
            }
        }
        Ok(_) | Err(_) => ArtifactCause::Io {
            operation: "open artifact root",
            detail: source.to_string(),
        },
    }
}

/// Classifies one descriptor-relative open refusal through the same parent.
#[cfg(unix)]
fn component_open_cause(
    parent: BorrowedFd<'_>,
    name: &str,
    path: &Path,
    operation: &'static str,
    expected: ArtifactComponent,
    source: Errno,
) -> ArtifactCause {
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
            ArtifactCause::Symlink {
                path: path.to_path_buf(),
            }
        }
        Ok(stat)
            if expected == ArtifactComponent::Parent
                && FileType::from_raw_mode(stat.st_mode) != FileType::Directory =>
        {
            ArtifactCause::NotDirectory {
                path: path.to_path_buf(),
            }
        }
        Ok(_) if expected == ArtifactComponent::Leaf => ArtifactCause::Existing {
            path: path.to_path_buf(),
        },
        Ok(_) | Err(_) => ArtifactCause::Io {
            operation,
            detail: source.to_string(),
        },
    }
}

/// Classifies a generated-leaf open refusal without using pathname evidence
/// as the successful authority.
#[cfg(unix)]
fn generated_leaf_open_cause(
    parent: BorrowedFd<'_>,
    name: &str,
    path: &Path,
    source: Errno,
) -> ArtifactCause {
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
            ArtifactCause::Symlink {
                path: path.to_path_buf(),
            }
        }
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile => {
            ArtifactCause::WrongType {
                path: path.to_path_buf(),
                expected: "regular file",
                actual: artifact_kind(FileType::from_raw_mode(stat.st_mode)),
            }
        }
        Ok(_) | Err(_) => ArtifactCause::Io {
            operation: "open generated artifact leaf",
            detail: source.to_string(),
        },
    }
}

/// The exact owned path and byte count of an incomplete artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialArtifact {
    /// The owned artifact path.
    path: OwnedArtifactPath,
    /// Bytes successfully written before refusal.
    total_bytes: u64,
}

impl PartialArtifact {
    /// Records the exact evidence left by an incomplete stream.
    #[inline]
    #[must_use]
    const fn new(path: OwnedArtifactPath, total_bytes: u64) -> Self {
        Self { path, total_bytes }
    }

    /// The exact owned artifact path.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        self.path.path()
    }

    /// Bytes successfully written before refusal.
    #[inline]
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
}

/// One descriptor-relative cleanup refusal retained beside its primary cause.
#[expect(
    clippy::exhaustive_structs,
    reason = "rollback evidence is exactly operation, path, and operating-system detail"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRollbackRefusal {
    /// The exact descriptor-relative cleanup operation.
    pub operation: &'static str,
    /// The diagnostic path of the refused created entry.
    pub path: PathBuf,
    /// The exact operating-system or identity refusal.
    pub detail: String,
}

/// The typed primary cause of an artifact refusal.
#[expect(
    clippy::exhaustive_enums,
    reason = "the artifact refusal set is closed; new causes must break every handler"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactCause {
    /// An artifact or pipe input/output operation failed.
    Io {
        /// The operation that failed.
        operation: &'static str,
        /// The operating-system refusal.
        detail: String,
    },
    /// One artifact exceeded its request-specific limit.
    Limit {
        /// The configured byte limit.
        limit: u64,
        /// The attempted total, absent only on integer overflow.
        observed: Option<u64>,
    },
    /// Complete artifacts exceeded the invocation-wide limit.
    AggregateLimit {
        /// The configured aggregate byte limit.
        limit: u64,
        /// The attempted aggregate, absent only on integer overflow.
        observed: Option<u64>,
    },
    /// A one-shot generated artifact request was already consumed.
    ConsumedRequest {
        /// The generated output whose request was consumed.
        path: PathBuf,
    },
    /// A path component resolved to a symbolic link.
    Symlink {
        /// The exact refused component.
        path: PathBuf,
    },
    /// A create-new leaf already existed.
    Existing {
        /// The exact refused leaf.
        path: PathBuf,
    },
    /// A required directory component had another filesystem type.
    NotDirectory {
        /// The exact refused component.
        path: PathBuf,
    },
    /// An existing parent was not created and recorded by this invocation.
    UnownedParent {
        /// The exact refused component.
        path: PathBuf,
    },
    /// An opened object had the wrong filesystem type.
    WrongType {
        /// The exact refused component.
        path: PathBuf,
        /// The required filesystem type.
        expected: &'static str,
        /// The observed filesystem type.
        actual: &'static str,
    },
    /// An opened object was not owned by the effective user.
    WrongOwner {
        /// The exact refused component.
        path: PathBuf,
        /// The effective user ID required by the invocation.
        expected: u32,
        /// The observed owner ID.
        actual: u32,
    },
    /// An opened object did not have the exact owner-only mode.
    WrongMode {
        /// The exact refused component.
        path: PathBuf,
        /// The exact required mode.
        expected: u32,
        /// The observed mode.
        actual: u32,
    },
    /// A created leaf did not have exactly one hard link.
    WrongLinkCount {
        /// The exact refused leaf.
        path: PathBuf,
        /// The exact required link count.
        expected: u64,
        /// The observed link count.
        actual: u64,
    },
    /// An opened descriptor lacked close-on-exec.
    MissingCloseOnExec {
        /// The object whose descriptor flags were refused.
        path: PathBuf,
    },
    /// A path minted by another root object was presented for mutation.
    ForeignRoot {
        /// The root object required by the creator.
        expected: PathBuf,
        /// The root object that minted the path.
        actual: PathBuf,
    },
    /// A previously bound lexical component resolved to another object.
    IdentityChanged {
        /// The component whose stable binding changed.
        path: PathBuf,
    },
    /// A retained artifact changed size during final verification.
    SizeChanged {
        /// The artifact whose size changed.
        path: PathBuf,
        /// The size first verified after child completion.
        expected: u64,
        /// The size observed during final verification.
        actual: u64,
    },
    /// The platform cannot provide the required descriptor-relative calls.
    UnsupportedPlatform {
        /// The refused capability operation.
        operation: &'static str,
    },
    /// Setup failed and one or more created entries could not be rolled back.
    Rollback {
        /// The original setup refusal.
        primary: Box<Self>,
        /// The first exact cleanup refusal in deepest-first order.
        first_refusal: ArtifactRollbackRefusal,
        /// Any remaining cleanup refusals in deepest-first order.
        additional_refusals: Vec<ArtifactRollbackRefusal>,
    },
}

impl fmt::Display for ArtifactCause {
    #[expect(
        clippy::too_many_lines,
        reason = "the closed typed cause display preserves every refusal detail"
    )]
    #[inline]
    #[expect(
        clippy::manual_saturating_arithmetic,
        reason = "the configured policy forbids saturating_add while rollback counts must not wrap"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { operation, detail } => write!(f, "{operation} failed: {detail}"),
            Self::Limit { limit, observed } => write!(
                f,
                "artifact limit {limit} was exceeded at {}",
                observed.map_or_else(|| "integer overflow".to_owned(), |value| value.to_string())
            ),
            Self::AggregateLimit { limit, observed } => write!(
                f,
                "aggregate limit {limit} was exceeded at {}",
                observed.map_or_else(|| "integer overflow".to_owned(), |value| value.to_string())
            ),
            Self::ConsumedRequest { path } => write!(
                f,
                "generated artifact request for {} was already consumed",
                path.display()
            ),
            Self::Symlink { path } => {
                write!(f, "path component {} is a symbolic link", path.display())
            }
            Self::Existing { path } => {
                write!(f, "artifact leaf {} already exists", path.display())
            }
            Self::NotDirectory { path } => {
                write!(f, "path component {} is not a directory", path.display())
            }
            Self::UnownedParent { path } => write!(
                f,
                "path component {} is not owned by this invocation",
                path.display()
            ),
            Self::WrongType {
                path,
                expected,
                actual,
            } => write!(
                f,
                "path component {} must be {expected}, not {actual}",
                path.display()
            ),
            Self::WrongOwner {
                path,
                expected,
                actual,
            } => write!(
                f,
                "path component {} must be owned by {expected}, not {actual}",
                path.display()
            ),
            Self::WrongMode {
                path,
                expected,
                actual,
            } => write!(
                f,
                "path component {} must have mode {expected:#o}, not {actual:#o}",
                path.display()
            ),
            Self::WrongLinkCount {
                path,
                expected,
                actual,
            } => write!(
                f,
                "path component {} must have {expected} link, not {actual}",
                path.display()
            ),
            Self::MissingCloseOnExec { path } => write!(
                f,
                "artifact descriptor for {} must be close-on-exec",
                path.display()
            ),
            Self::ForeignRoot { expected, actual } => write!(
                f,
                "artifact root {} differs from creator root {}",
                actual.display(),
                expected.display()
            ),
            Self::IdentityChanged { path } => write!(
                f,
                "path component {} changed filesystem identity",
                path.display()
            ),
            Self::SizeChanged {
                path,
                expected,
                actual,
            } => write!(
                f,
                "artifact {} changed size from {expected} to {actual}",
                path.display()
            ),
            Self::UnsupportedPlatform { operation } => {
                write!(f, "{operation} requires Unix descriptor confinement")
            }
            Self::Rollback {
                primary,
                additional_refusals,
                ..
            } => write!(
                f,
                "{primary}; {} descriptor-relative rollback operation(s) refused",
                additional_refusals
                    .len()
                    .checked_add(1)
                    .unwrap_or(usize::MAX)
            ),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the default Error methods correctly expose no lower-level typed source"
)]
impl error::Error for ArtifactCause {}

/// One child whose complete standard output must become an owned artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRequest {
    /// The exact child process to run.
    child: ChildRequest,
    /// The create-new path for complete standard output.
    stdout: OwnedArtifactPath,
    /// The maximum complete standard-output size.
    limit: NonZeroU64,
}

impl ArtifactRequest {
    /// Binds one child to a create-new output path and byte limit.
    #[inline]
    #[must_use]
    pub const fn new(child: ChildRequest, stdout: OwnedArtifactPath, limit: NonZeroU64) -> Self {
        Self {
            child,
            stdout,
            limit,
        }
    }

    /// The exact child whose standard output is redirected.
    #[inline]
    #[must_use]
    pub const fn child(&self) -> &ChildRequest {
        &self.child
    }

    /// The create-new path that must receive complete standard output.
    #[inline]
    #[must_use]
    pub const fn stdout(&self) -> &OwnedArtifactPath {
        &self.stdout
    }

    /// The maximum complete artifact size in bytes.
    #[inline]
    #[must_use]
    pub const fn limit(&self) -> NonZeroU64 {
        self.limit
    }
}

/// One post-spawn artifact refusal with all reaped evidence bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactFailure {
    /// The exact request that started the child.
    request: ArtifactRequest,
    /// The typed primary refusal.
    cause: ArtifactCause,
    /// The reaped child's unchanged bounded evidence.
    child: ChildResult,
    /// The incomplete artifact bytes left by that child.
    partial: PartialArtifact,
}

impl ArtifactFailure {
    /// Binds one refusal to its exact request and reaped evidence.
    #[inline]
    #[must_use]
    const fn new(
        request: ArtifactRequest,
        cause: ArtifactCause,
        child: ChildResult,
        partial: PartialArtifact,
    ) -> Self {
        Self {
            request,
            cause,
            child,
            partial,
        }
    }

    /// The exact request that started the child.
    #[inline]
    #[must_use]
    pub const fn request(&self) -> &ArtifactRequest {
        &self.request
    }

    /// The typed primary refusal.
    #[inline]
    #[must_use]
    pub const fn cause(&self) -> &ArtifactCause {
        &self.cause
    }

    /// The reaped child's unchanged bounded evidence.
    #[inline]
    #[must_use]
    pub const fn child(&self) -> &ChildResult {
        &self.child
    }

    /// The exact incomplete artifact evidence.
    #[inline]
    #[must_use]
    pub const fn partial(&self) -> &PartialArtifact {
        &self.partial
    }
}

/// One complete, bounded, invocation-owned standard-output artifact.
#[derive(Debug)]
pub struct CompleteArtifact {
    /// The create-new path that received every byte.
    path: OwnedArtifactPath,
    /// The complete byte count written to the artifact.
    total_bytes: u64,
    /// The retained open handle that authorizes complete reads.
    reader: File,
}

impl CompleteArtifact {
    /// Records a complete artifact after bounded streaming succeeds.
    #[inline]
    #[must_use]
    const fn new(path: OwnedArtifactPath, total_bytes: u64, reader: File) -> Self {
        Self {
            path,
            total_bytes,
            reader,
        }
    }

    /// The exact owned artifact path.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        self.path.path()
    }

    /// The complete artifact size in bytes.
    #[inline]
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// The retained open handle for parsing complete bytes.
    #[inline]
    #[must_use]
    pub(crate) const fn reader(&self) -> &File {
        &self.reader
    }
}

/// One unforgeable one-shot generated-request identity.
#[derive(Debug)]
struct GeneratedRequestToken(AtomicBool);

impl GeneratedRequestToken {
    /// Starts one unconsumed generated request.
    const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Consumes this request exactly once across every evidence clone.
    fn consume(&self) -> bool {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// Which generated parent boundary setup owns before the child starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeneratedParent {
    /// Setup owns and creates every parent; the child creates only the leaf.
    Prepared,
    /// The child creates the final parent and its leaf as one tool-owned tree.
    ChildCreated,
}

/// One child and the artifact it must generate under an owned root.
#[derive(Debug, Clone)]
pub struct GeneratedArtifactRequest {
    /// The exact child that generated the artifact.
    child: ChildRequest,
    /// The invocation-owned generated artifact path.
    output: OwnedArtifactPath,
    /// The maximum complete artifact size.
    limit: NonZeroU64,
    /// Which final parent boundary belongs to the child.
    parent: GeneratedParent,
    /// The shared one-shot identity of this exact request minting.
    token: Arc<GeneratedRequestToken>,
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the default inequality is exactly the negation of one-shot request identity"
)]
impl PartialEq for GeneratedArtifactRequest {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.token, &other.token)
            && self.child == other.child
            && self.output == other.output
            && self.limit == other.limit
            && self.parent == other.parent
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the marker methods add no behavior to one-shot request identity"
)]
impl Eq for GeneratedArtifactRequest {}

impl GeneratedArtifactRequest {
    /// The exact child that generated the artifact.
    #[inline]
    #[must_use]
    pub const fn child(&self) -> &ChildRequest {
        &self.child
    }

    /// The invocation-owned generated artifact path.
    #[inline]
    #[must_use]
    pub const fn output(&self) -> &OwnedArtifactPath {
        &self.output
    }

    /// The maximum complete artifact size in bytes.
    #[inline]
    #[must_use]
    pub const fn limit(&self) -> NonZeroU64 {
        self.limit
    }

    /// Consumes the private execution authority exactly once.
    fn consume(&self) -> bool {
        self.token.consume()
    }
}

/// One generated child that never started plus exact setup rollback evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedArtifactSpawnFailure {
    /// The whole consumed generated-artifact request.
    request: GeneratedArtifactRequest,
    /// The exact typed spawn refusal.
    cause: SpawnFailure,
    /// Every descriptor-relative setup rollback refusal, when non-empty.
    rollback_refusals: Option<RollbackRefusals>,
}

impl GeneratedArtifactSpawnFailure {
    /// The exact request whose child never started.
    #[inline]
    #[must_use]
    pub const fn request(&self) -> &GeneratedArtifactRequest {
        &self.request
    }

    /// The exact spawn refusal.
    #[inline]
    #[must_use]
    pub const fn cause(&self) -> &SpawnFailure {
        &self.cause
    }

    /// Every rollback refusal in descriptor-relative cleanup order.
    #[inline]
    pub fn rollback_refusals(&self) -> impl Iterator<Item = &ArtifactRollbackRefusal> {
        self.rollback_refusals
            .iter()
            .flat_map(RollbackRefusals::iter)
    }
}

/// One generated child that started and became quiescent before an ordinary
/// execution refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedArtifactChildFailure {
    /// The whole consumed generated-artifact request.
    request: GeneratedArtifactRequest,
    /// The unchanged ordinary post-start refusal.
    cause: Box<Error>,
}

impl GeneratedArtifactChildFailure {
    /// The exact request whose started child could not produce full evidence.
    #[inline]
    #[must_use]
    pub const fn request(&self) -> &GeneratedArtifactRequest {
        &self.request
    }

    /// The unchanged ordinary post-start refusal.
    #[inline]
    #[must_use]
    pub const fn cause(&self) -> &Error {
        &self.cause
    }
}

/// One generated-artifact refusal after the child was reaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedArtifactFailure {
    /// The exact generated-artifact request.
    request: GeneratedArtifactRequest,
    /// The typed primary refusal.
    cause: ArtifactCause,
    /// The unchanged reaped child evidence.
    child: ChildResult,
}

impl GeneratedArtifactFailure {
    /// The exact request that produced the refused artifact.
    #[inline]
    #[must_use]
    pub const fn request(&self) -> &GeneratedArtifactRequest {
        &self.request
    }

    /// The typed primary refusal.
    #[inline]
    #[must_use]
    pub const fn cause(&self) -> &ArtifactCause {
        &self.cause
    }

    /// The unchanged reaped child evidence.
    #[inline]
    #[must_use]
    pub const fn child(&self) -> &ChildResult {
        &self.child
    }
}

/// One reaped child and its verified generated artifact.
#[derive(Debug)]
pub struct GeneratedArtifactResult {
    /// The exact one-shot request consumed by this execution.
    request: GeneratedArtifactRequest,
    /// The unchanged reaped child evidence.
    child: ChildResult,
    /// The retained verified generated artifact.
    artifact: CompleteArtifact,
}

impl GeneratedArtifactResult {
    /// The exact consumed request.
    #[inline]
    #[must_use]
    pub const fn request(&self) -> &GeneratedArtifactRequest {
        &self.request
    }

    /// The unchanged reaped child evidence.
    #[inline]
    #[must_use]
    pub const fn child(&self) -> &ChildResult {
        &self.child
    }

    /// The descriptor-authorized generated artifact at reader offset zero.
    #[inline]
    #[must_use]
    pub const fn artifact(&self) -> &CompleteArtifact {
        &self.artifact
    }
}

/// Exact evidence from one generated-artifact execution that was cancelled.
///
/// Before-start evidence retains the consumed one-shot request and the exact
/// aggregate charge already owned by its executor. Started evidence also
/// retains the constructively reaped child and any verified partial artifact.
#[derive(Debug)]
pub(crate) struct GeneratedArtifactCancellation {
    /// The whole consumed generated-artifact request.
    request: GeneratedArtifactRequest,
    /// The exact cancellation transition reached by this request.
    state: GeneratedArtifactCancellationState,
    /// The executor's exact aggregate charge at the cancellation event.
    aggregate_used_bytes: u64,
}

/// The two constructively valid generated cancellation transitions.
#[derive(Debug)]
enum GeneratedArtifactCancellationState {
    /// Cancellation consumed the request before its child started.
    BeforeStart,
    /// The admitted child started and was constructively reaped.
    #[cfg(any(test, unix))]
    StartedAndReaped(Box<StartedGeneratedCancellation>),
}

/// Exact evidence retained after a generated child was reaped.
#[cfg(any(test, unix))]
#[derive(Debug)]
struct StartedGeneratedCancellation {
    /// The exact reaped child evidence.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the private carrier retains exact reaped evidence through projection"
        )
    )]
    child: ChildResult,
    /// A descriptor-authorized partial, absent when the child created none.
    partial: Option<RetainedPartialArtifact>,
}

/// One verified incomplete generated artifact with retained read authority.
#[cfg(any(test, unix))]
#[derive(Debug)]
struct RetainedPartialArtifact {
    /// The root-bound path and exact byte count.
    evidence: PartialArtifact,
    /// The verified descriptor retained at reader offset zero.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "retaining the descriptor preserves authority until evidence is dropped"
        )
    )]
    reader: File,
}

impl GeneratedArtifactCancellation {
    /// Retains one consumed request cancelled before its child started.
    #[inline]
    #[must_use]
    const fn before_start(request: GeneratedArtifactRequest, aggregate_used_bytes: u64) -> Self {
        Self {
            request,
            state: GeneratedArtifactCancellationState::BeforeStart,
            aggregate_used_bytes,
        }
    }

    /// Binds an injected reaped cancellation to its exact artifact state.
    ///
    /// Returns `None` if a supplied partial artifact was not minted for the
    /// same output or if its bytes exceed the executor's total charge.
    #[inline]
    #[must_use]
    #[cfg(test)]
    #[expect(
        clippy::expect_used,
        reason = "the test-only constructor requires an infallible retained descriptor witness"
    )]
    pub(crate) fn started_and_reaped(
        request: GeneratedArtifactRequest,
        child: ChildResult,
        partial_artifact: Option<PartialArtifact>,
        written_bytes: u64,
        aggregate_used_bytes: u64,
        cancellation: &Cancellation,
    ) -> Option<Self> {
        if !request.consume()
            || !cancellation.requested()
            || partial_artifact.as_ref().is_some_and(|artifact| {
                artifact.path != *request.output() || artifact.total_bytes > aggregate_used_bytes
            })
            || partial_artifact
                .as_ref()
                .map_or(0, PartialArtifact::total_bytes)
                != written_bytes
        {
            return None;
        }
        let retained_partial = partial_artifact.map(|evidence| RetainedPartialArtifact {
            evidence,
            reader: tempfile::tempfile()
                .expect("the injected retained partial descriptor must open"),
        });
        Some(Self::from_reaped(
            request,
            child,
            retained_partial,
            aggregate_used_bytes,
        ))
    }

    /// Binds one constructively reaped child to its verified partial state.
    #[cfg(any(test, unix))]
    fn from_reaped(
        request: GeneratedArtifactRequest,
        child: ChildResult,
        partial: Option<RetainedPartialArtifact>,
        aggregate_used_bytes: u64,
    ) -> Self {
        Self {
            request,
            state: GeneratedArtifactCancellationState::StartedAndReaped(Box::new(
                StartedGeneratedCancellation { child, partial },
            )),
            aggregate_used_bytes,
        }
    }

    /// The exact consumed generated request.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn request(&self) -> &GeneratedArtifactRequest {
        &self.request
    }

    /// Whether this evidence retains this exact executor's stable authority.
    #[inline]
    pub(crate) fn belongs_to(&self, executor: &ProcessArtifactExecutor) -> bool {
        executor.owns(self.request.output())
            && match &self.state {
                GeneratedArtifactCancellationState::BeforeStart => true,
                #[cfg(any(test, unix))]
                GeneratedArtifactCancellationState::StartedAndReaped(evidence) => {
                    evidence.partial.as_ref().is_none_or(|artifact| {
                        artifact.evidence.path == *self.request.output()
                            && artifact.evidence.total_bytes <= self.aggregate_used_bytes
                    })
                }
            }
    }

    /// The exact reaped child, absent only when cancellation prevented start.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn child(&self) -> Option<&ChildResult> {
        match &self.state {
            GeneratedArtifactCancellationState::BeforeStart => None,
            GeneratedArtifactCancellationState::StartedAndReaped(evidence) => Some(&evidence.child),
        }
    }

    /// The verified partial artifact, absent before start or when none existed.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) fn partial(&self) -> Option<&PartialArtifact> {
        match &self.state {
            GeneratedArtifactCancellationState::BeforeStart => None,
            GeneratedArtifactCancellationState::StartedAndReaped(evidence) => {
                evidence.partial.as_ref().map(|artifact| &artifact.evidence)
            }
        }
    }

    /// The retained partial descriptor, absent before start or without a leaf.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) fn partial_reader(&self) -> Option<&File> {
        match &self.state {
            GeneratedArtifactCancellationState::BeforeStart => None,
            GeneratedArtifactCancellationState::StartedAndReaped(evidence) => {
                evidence.partial.as_ref().map(|artifact| &artifact.reader)
            }
        }
    }

    /// The exact aggregate charge retained by the executor.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn aggregate_used_bytes(&self) -> u64 {
        self.aggregate_used_bytes
    }
}

/// Exact evidence from one streamed artifact execution that was cancelled.
///
/// Before-start evidence retains a validated root-bound request without a
/// filesystem or budget mutation. Started evidence also retains the reaped
/// child and its descriptor-authorized committed prefix.
#[derive(Debug)]
pub(crate) struct ArtifactCancellation {
    /// The exact request admitted at the cancellable boundary.
    request: ArtifactRequest,
    /// The sole constructively valid cancellation transition.
    state: ArtifactCancellationState,
    /// The executor's aggregate charge after cancellation finalization.
    aggregate_used_bytes: u64,
}

/// The two constructively valid streamed-artifact cancellation transitions.
#[derive(Debug)]
enum ArtifactCancellationState {
    /// Cancellation closed admission before descriptor creation and spawn.
    BeforeStart,
    /// An admitted child was stopped, reaped, joined, and finalized.
    #[cfg(any(test, unix))]
    StartedAndReaped(Box<StartedArtifactCancellation>),
}

/// One borrowed constructively valid streamed-artifact cancellation state.
pub(crate) enum ArtifactCancellationEvidence<'evidence> {
    /// Cancellation closed admission before descriptor creation and spawn.
    BeforeStart,
    /// An admitted child was reaped with its descriptor-authorized prefix.
    StartedAndReaped {
        /// The exact constructively reaped child evidence.
        child: &'evidence ChildResult,
        /// The descriptor-authorized committed stdout prefix.
        partial: &'evidence PartialArtifact,
    },
}

/// Exact evidence retained after one streamed artifact child was reaped.
#[cfg(any(test, unix))]
#[derive(Debug)]
struct StartedArtifactCancellation {
    /// The exact constructively reaped child evidence.
    child: ChildResult,
    /// The descriptor-authorized committed stdout prefix.
    partial: RetainedPartialArtifact,
}

impl ArtifactCancellation {
    /// Builds one deterministic before-start carrier for direct owner tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn before_start_for_test(
        request: ArtifactRequest,
        aggregate_used_bytes: u64,
    ) -> Self {
        Self::before_start(request, aggregate_used_bytes)
    }

    /// Builds one deterministic started-and-reaped carrier for direct owner tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn started_and_reaped_for_test(
        request: ArtifactRequest,
        child: ChildResult,
        written_bytes: u64,
        reader: File,
        aggregate_used_bytes: u64,
    ) -> Self {
        let path = request.stdout().clone();
        Self {
            request,
            state: ArtifactCancellationState::StartedAndReaped(Box::new(
                StartedArtifactCancellation {
                    child,
                    partial: RetainedPartialArtifact {
                        evidence: PartialArtifact::new(path, written_bytes),
                        reader,
                    },
                },
            )),
            aggregate_used_bytes,
        }
    }

    /// Retains one validated request cancelled before any setup mutation.
    #[inline]
    #[must_use]
    const fn before_start(request: ArtifactRequest, aggregate_used_bytes: u64) -> Self {
        Self {
            request,
            state: ArtifactCancellationState::BeforeStart,
            aggregate_used_bytes,
        }
    }

    /// Converts one finalized cancelled child into exact partial evidence.
    #[cfg(any(test, unix))]
    fn from_reaped(
        request: ArtifactRequest,
        result: ArtifactResult,
        aggregate_used_bytes: u64,
    ) -> Self {
        let ArtifactResult { child, stdout } = result;
        let CompleteArtifact {
            path,
            total_bytes,
            reader,
        } = stdout;
        Self {
            request,
            state: ArtifactCancellationState::StartedAndReaped(Box::new(
                StartedArtifactCancellation {
                    child,
                    partial: RetainedPartialArtifact {
                        evidence: PartialArtifact::new(path, total_bytes),
                        reader,
                    },
                },
            )),
            aggregate_used_bytes,
        }
    }

    /// The exact request admitted at the cancellable boundary.
    #[inline]
    #[must_use]
    pub(crate) const fn request(&self) -> &ArtifactRequest {
        &self.request
    }

    /// Borrows the sole constructively valid cancellation state.
    #[inline]
    #[must_use]
    pub(crate) const fn evidence(&self) -> ArtifactCancellationEvidence<'_> {
        match &self.state {
            ArtifactCancellationState::BeforeStart => ArtifactCancellationEvidence::BeforeStart,
            #[cfg(any(test, unix))]
            ArtifactCancellationState::StartedAndReaped(evidence) => {
                ArtifactCancellationEvidence::StartedAndReaped {
                    child: &evidence.child,
                    partial: &evidence.partial.evidence,
                }
            }
        }
    }

    /// The reaped child, absent only when cancellation prevented start.
    #[inline]
    #[must_use]
    pub(crate) const fn child(&self) -> Option<&ChildResult> {
        match &self.state {
            ArtifactCancellationState::BeforeStart => None,
            #[cfg(any(test, unix))]
            ArtifactCancellationState::StartedAndReaped(evidence) => Some(&evidence.child),
        }
    }

    /// The descriptor-authorized prefix, absent only before start.
    #[inline]
    #[must_use]
    pub(crate) const fn partial(&self) -> Option<&PartialArtifact> {
        match &self.state {
            ArtifactCancellationState::BeforeStart => None,
            #[cfg(any(test, unix))]
            ArtifactCancellationState::StartedAndReaped(evidence) => {
                Some(&evidence.partial.evidence)
            }
        }
    }

    /// The retained prefix descriptor at offset zero, absent before start.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn partial_reader(&self) -> Option<&File> {
        match &self.state {
            ArtifactCancellationState::BeforeStart => None,
            ArtifactCancellationState::StartedAndReaped(evidence) => Some(&evidence.partial.reader),
        }
    }

    /// The aggregate charge retained after cancellation finalization.
    #[inline]
    #[must_use]
    pub(crate) const fn aggregate_used_bytes(&self) -> u64 {
        self.aggregate_used_bytes
    }

    /// Whether this evidence retains this exact executor's stable authority.
    #[inline]
    #[cfg(test)]
    pub(crate) fn belongs_to(&self, executor: &ProcessArtifactExecutor) -> bool {
        executor.owns(self.request.stdout())
            && match &self.state {
                ArtifactCancellationState::BeforeStart => true,
                #[cfg(any(test, unix))]
                ArtifactCancellationState::StartedAndReaped(evidence) => {
                    evidence.partial.evidence.path == *self.request.stdout()
                        && evidence.partial.evidence.total_bytes <= self.aggregate_used_bytes
                }
            }
    }
}

/// One child result plus its complete standard-output artifact.
#[derive(Debug)]
pub struct ArtifactResult {
    /// The unchanged bounded child evidence.
    child: ChildResult,
    /// The proven-complete standard-output artifact.
    stdout: CompleteArtifact,
}

impl ArtifactResult {
    /// Records one child result and its proven-complete artifact.
    #[inline]
    #[must_use]
    const fn new(child: ChildResult, stdout: CompleteArtifact) -> Self {
        Self { child, stdout }
    }

    /// The unchanged bounded child evidence.
    #[inline]
    #[must_use]
    pub const fn child(&self) -> &ChildResult {
        &self.child
    }

    /// The complete standard-output artifact.
    #[inline]
    #[must_use]
    pub const fn stdout(&self) -> &CompleteArtifact {
        &self.stdout
    }
}

/// Whether one cancellable execution completed or stopped with exact evidence.
///
/// The carrier is affine: neither it nor either evidence branch implements
/// [`Clone`]. A cancelled execution therefore cannot be reduced to a copyable
/// tag that loses the request or an already reaped child.
#[derive(Debug)]
pub(crate) enum ChildExecution<Completed, Cancelled> {
    /// The execution completed with its existing exact evidence.
    Completed(Completed),
    /// Cancellation stopped the execution with its exact retained evidence.
    Cancelled(Cancelled),
}

/// One unforgeable result from a public executor's cancellation boundary.
///
/// Construction and exact cancellation evidence stay private. Public callers
/// may observe whether the child completed without gaining authority to mint
/// a started-and-reaped cancellation state.
#[derive(Debug)]
pub struct CancellableChildExecution(ChildExecution<ChildResult, CancelledChild>);

impl CancellableChildExecution {
    /// Whether cancellation prevented or stopped this exact child.
    #[inline]
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self.0, ChildExecution::Cancelled(_))
    }

    /// The completed child result, absent only when cancellation won.
    #[inline]
    #[must_use]
    pub const fn completed(&self) -> Option<&ChildResult> {
        match &self.0 {
            ChildExecution::Completed(child) => Some(child),
            ChildExecution::Cancelled(_cancelled) => None,
        }
    }

    /// Restores the exact private evidence carrier inside this crate.
    #[inline]
    fn into_execution(self) -> ChildExecution<ChildResult, CancelledChild> {
        self.0
    }
}

/// Exact private evidence from one cancelled ordinary child.
#[derive(Debug)]
pub(crate) struct CancelledChild {
    /// The exact request admitted at the cancellable boundary.
    request: ChildRequest,
    /// The sole constructively valid cancellation transition.
    state: CancelledChildState,
}

/// The two exact ordinary-child cancellation transitions.
#[derive(Debug)]
enum CancelledChildState {
    /// Cancellation refused the child before spawn.
    BeforeStart,
    /// Cancellation stopped the admitted child after constructive reap.
    StartedAndReaped(ChildResult),
}

impl CancelledChild {
    /// Retains one request refused before its child started.
    #[inline]
    const fn before_start(request: ChildRequest) -> Self {
        Self {
            request,
            state: CancelledChildState::BeforeStart,
        }
    }

    /// Retains one real child only after the owned lifecycle proved reap.
    #[inline]
    const fn from_reaped(request: ChildRequest, child: ChildResult) -> Self {
        Self {
            request,
            state: CancelledChildState::StartedAndReaped(child),
        }
    }

    /// Retains an injected child only after cancellation was requested.
    #[cfg(test)]
    pub(crate) fn started_and_reaped(
        request: ChildRequest,
        child: ChildResult,
        cancellation: &Cancellation,
    ) -> Option<Self> {
        cancellation
            .requested()
            .then_some(Self::from_reaped(request, child))
    }

    /// The exact request admitted at the cancellable boundary.
    #[inline]
    #[must_use]
    pub(crate) const fn request(&self) -> &ChildRequest {
        &self.request
    }

    /// The exact reaped child, absent only when cancellation prevented start.
    #[inline]
    #[must_use]
    pub(crate) const fn child(&self) -> Option<&ChildResult> {
        match &self.state {
            CancelledChildState::BeforeStart => None,
            CancelledChildState::StartedAndReaped(child) => Some(child),
        }
    }
}

/// The stronger child boundary for complete bounded standard output.
pub trait ArtifactExecutor: Executor {
    /// Streams standard output to a create-new owned artifact.
    ///
    /// # Errors
    ///
    /// Returns an error if the child, artifact, or configured byte
    /// bounds cannot complete without losing evidence.
    fn execute_artifact(&self, request: &ArtifactRequest) -> Result<ArtifactResult, Error>;
}

/// The child-process boundary.
pub trait Executor: fmt::Debug {
    /// Runs one child to completion and records its bounded output.
    ///
    /// # Errors
    ///
    /// Returns an error when the child cannot start or its output
    /// cannot be recorded.
    fn execute(&self, request: &ChildRequest) -> Result<ChildResult, Error>;

    /// Runs one child while retaining scheduler cancellation authority.
    ///
    /// The default prevents a new start after cancellation. Process-owning
    /// executors override it to keep an admitted handle through stop, reap,
    /// and both drain joins.
    ///
    /// # Errors
    ///
    /// Returns the same spawn, capture, read, or lifecycle refusal as
    /// [`Self::execute`].
    #[inline]
    fn execute_cancellable(
        &self,
        request: &ChildRequest,
        cancellation: &Cancellation,
    ) -> Result<CancellableChildExecution, Error> {
        default_execute_cancellable(self, request, cancellation)
    }
}

/// Preserves natural completion and pre-start cancellation for injected seams.
#[inline]
pub(crate) fn default_execute_cancellable<E>(
    executor: &E,
    request: &ChildRequest,
    cancellation: &Cancellation,
) -> Result<CancellableChildExecution, Error>
where
    E: Executor + ?Sized,
{
    if cancellation.requested() {
        return Ok(CancellableChildExecution(ChildExecution::Cancelled(
            CancelledChild::before_start(request.clone()),
        )));
    }
    executor
        .execute(request)
        .map(ChildExecution::Completed)
        .map(CancellableChildExecution)
}

/// Preserves natural completion and pre-start cancellation for injected
/// streamed-artifact seams.
///
/// The production `ProcessArtifactExecutor` does not use this fallback: its
/// concrete method owns registration, setup, spawn, stop, reap, and joins.
#[inline]
#[cfg(test)]
pub(crate) fn default_execute_artifact_cancellable<E>(
    executor: &E,
    request: &ArtifactRequest,
    cancellation: &Cancellation,
    aggregate_used_bytes: u64,
) -> Result<ChildExecution<ArtifactResult, ArtifactCancellation>, Error>
where
    E: ArtifactExecutor + ?Sized,
{
    if cancellation.requested() {
        return Ok(ChildExecution::Cancelled(
            ArtifactCancellation::before_start(request.clone(), aggregate_used_bytes),
        ));
    }
    executor
        .execute_artifact(request)
        .map(ChildExecution::Completed)
}

/// Runs one ordinary child through the current cancellation contract.
///
/// A process-owning executor atomically registers its start and retains the
/// admitted child through one stop, constructive reap, and both drain joins.
/// Deterministic injected executors retain the default pre-start boundary.
pub(crate) fn execute_cancellable<E>(
    executor: &E,
    request: &ChildRequest,
    cancellation: &Cancellation,
) -> Result<ChildExecution<ChildResult, CancelledChild>, Error>
where
    E: Executor + ?Sized,
{
    executor
        .execute_cancellable(request, cancellation)
        .map(CancellableChildExecution::into_execution)
}

/// The real child-process executor.
#[expect(
    clippy::exhaustive_structs,
    reason = "the real executor carries no configuration: a new field must break every constructor"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProcessExecutor;

impl Executor for ProcessExecutor {
    #[inline]
    fn execute(&self, request: &ChildRequest) -> Result<ChildResult, Error> {
        execute_with_stdout_limit(request, request.stdout_capture.limit())
    }

    #[inline]
    fn execute_cancellable(
        &self,
        request: &ChildRequest,
        cancellation: &Cancellation,
    ) -> Result<CancellableChildExecution, Error> {
        execute_process_cancellable(request, cancellation).map(CancellableChildExecution)
    }
}

/// The real invocation-scoped executor for complete output artifacts.
#[derive(Debug)]
pub struct ProcessArtifactExecutor {
    /// The one root capability that mints and creates this invocation's paths.
    root: OwnedArtifactRoot,
    /// The one byte allowance shared by every artifact in this invocation.
    budget: ArtifactBudget,
}

/// One injected generated-child execution boundary.
type GeneratedChildExecution<'operation> =
    Box<dyn FnOnce(&ChildRequest) -> GeneratedChildState<ChildResult> + 'operation>;

/// Binds one fallible setup result to its exact streamed-artifact request.
fn artifact_setup_result<T>(
    request: &ArtifactRequest,
    result: Result<T, ArtifactCause>,
) -> Result<T, Error> {
    result.map_err(|cause| Error::ArtifactSetup {
        request: Box::new(request.clone()),
        cause,
    })
}

/// Binds one fallible lifecycle result to its exact child request.
fn artifact_lifecycle_result<T>(
    request: &ChildRequest,
    result: Result<T, LifecycleFailure>,
) -> Result<T, Error> {
    result.map_err(|failure| lifecycle_error(request, failure))
}

impl ProcessArtifactExecutor {
    /// Writes one bounded invocation input through this executor's exact root.
    ///
    /// # Errors
    ///
    /// Returns the descriptor-confined artifact refusal when the canonical
    /// relative path cannot be created exactly once beneath the owned root or
    /// the complete input exceeds either its local or aggregate allowance, or
    /// the descriptor refuses a write. Aggregate accounting retains only bytes
    /// the descriptor accepted before any refusal.
    #[inline]
    pub(crate) fn write_input(
        &self,
        relative: RepositoryPath,
        input: &[u8],
        limit: NonZeroU64,
    ) -> Result<OwnedArtifactPath, ArtifactCause> {
        let total = u64::try_from(input.len()).unwrap_or(u64::MAX);
        if total > limit.get() {
            return Err(ArtifactCause::Limit {
                limit: limit.get(),
                observed: Some(total),
            });
        }
        let mut reservation = self.budget.reserve(total)?;
        let path = self.root.bind(relative);
        let mut file = self.root.create_new(&path)?;
        let mut progress = StreamProgress::EMPTY;
        for chunk in input.chunks(usize::from(u16::MAX)) {
            write_chunk(&mut file, chunk, &mut progress, &mut reservation)
                .map_err(|failure| failure.cause)?;
        }
        Ok(path)
    }

    /// The Cargo environment confined beneath this executor's owned root.
    #[inline]
    #[must_use]
    pub(crate) fn cargo_environment(&self) -> Vec<(String, String)> {
        let root = PathBuf::from(self.root.path.to_string());
        cargo_environment(&root.join("target"), &root.join("Cargo.lock"))
    }

    /// Validates one streamed request before cancellation may skip setup.
    #[cfg(unix)]
    fn validate_artifact_cancellation_request(
        &self,
        request: &ArtifactRequest,
    ) -> Result<(), Error> {
        if !self.root.owns(request.stdout()) {
            return Err(Error::ArtifactSetup {
                request: Box::new(request.clone()),
                cause: ArtifactCause::ForeignRoot {
                    expected: PathBuf::from(self.root.path.to_string()),
                    actual: PathBuf::from(request.stdout().root().to_string()),
                },
            });
        }
        artifact_setup_result(request, self.root.revalidate_root())
    }

    /// Consumes and validates one exact generated cancellation request.
    #[cfg(unix)]
    fn validate_generated_cancellation_request(
        &self,
        request: &GeneratedArtifactRequest,
    ) -> Result<OwnedArtifactPath, Error> {
        if !request.consume() {
            return Err(generated_artifact_setup_error(
                request,
                ArtifactCause::ConsumedRequest {
                    path: request.output().path().to_path_buf(),
                },
            ));
        }
        if !self.root.owns(request.output()) {
            return Err(generated_artifact_setup_error(
                request,
                ArtifactCause::ForeignRoot {
                    expected: PathBuf::from(self.root.path.to_string()),
                    actual: PathBuf::from(request.output().root().to_string()),
                },
            ));
        }
        self.root
            .revalidate_root()
            .map_err(|cause| generated_artifact_setup_error(request, cause))?;
        Ok(request.output().clone())
    }

    /// Opens one invocation-owned artifact root and starts an empty budget.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal unless `root` is an owner-only directory that
    /// can provide the platform's descriptor-confined creation contract.
    #[inline]
    pub fn new(root: AbsolutePath, aggregate_limit: NonZeroU64) -> Result<Self, ArtifactCause> {
        Ok(Self {
            root: OwnedArtifactRoot::open(root)?,
            budget: ArtifactBudget::new(aggregate_limit),
        })
    }

    /// The exact invocation-wide artifact allowance.
    #[inline]
    #[must_use]
    pub(crate) const fn aggregate_limit(&self) -> NonZeroU64 {
        self.budget.limit
    }

    /// Bytes charged to this exact executor in one invocation.
    pub(crate) fn used_bytes(&self) -> u64 {
        self.budget.used.load(Ordering::Acquire)
    }

    /// Whether one path belongs to this exact root-and-budget executor.
    ///
    /// The affine constructor creates the root token and budget together, so
    /// exact root-opening identity also identifies this executor's budget.
    #[inline]
    pub(crate) fn owns(&self, path: &OwnedArtifactPath) -> bool {
        self.root.owns(path)
    }

    /// Binds one exact child and artifact path to this executor's root.
    #[inline]
    #[must_use]
    pub fn request(
        &self,
        child: ChildRequest,
        stdout: RepositoryPath,
        limit: NonZeroU64,
    ) -> ArtifactRequest {
        ArtifactRequest::new(child, self.root.bind(stdout), limit)
    }

    /// Binds one child-generated output to this executor's exact root.
    #[inline]
    #[must_use]
    pub fn generated_request(
        &self,
        child: ChildRequest,
        output: RepositoryPath,
        limit: NonZeroU64,
    ) -> GeneratedArtifactRequest {
        GeneratedArtifactRequest {
            child,
            output: self.root.bind(output),
            limit,
            parent: GeneratedParent::Prepared,
            token: Arc::new(GeneratedRequestToken::new()),
        }
    }

    /// Binds a child-created final parent before constructing its child.
    #[inline]
    pub(crate) fn child_parent_generated_request(
        &self,
        output: RepositoryPath,
        limit: NonZeroU64,
        build_child: impl FnOnce(&OwnedArtifactPath) -> ChildRequest,
    ) -> GeneratedArtifactRequest {
        let bound_output = self.root.bind(output);
        let child = build_child(&bound_output);
        GeneratedArtifactRequest {
            child,
            output: bound_output,
            limit,
            parent: GeneratedParent::ChildCreated,
            token: Arc::new(GeneratedRequestToken::new()),
        }
    }

    /// Streams one artifact under the invocation's cancellation authority.
    ///
    /// Registration precedes descriptor creation and spawn. An admitted child
    /// uses the sole owned lifecycle and existing artifact finalizer before a
    /// cancellation result may retain its descriptor-authorized prefix.
    ///
    /// # Errors
    ///
    /// Returns the existing setup, spawn, stream, descriptor, diagnostic,
    /// lifecycle, wait, or panic behavior without relabelling it cancellation.
    #[cfg(unix)]
    #[expect(
        clippy::return_and_then,
        reason = "result chaining preserves the structurally unreachable pipe-refusal edge without an uncovered local branch"
    )]
    pub(crate) fn execute_artifact_cancellable(
        &self,
        request: &ArtifactRequest,
        cancellation: &Cancellation,
    ) -> Result<ChildExecution<ArtifactResult, ArtifactCancellation>, Error> {
        self.validate_artifact_cancellation_request(request)?;
        let (sender, receiver) = mpsc::channel::<DrainMessage>();
        let admission = cancellation.admit(sender.clone(), || {
            let writer = artifact_setup_result(request, self.root.create_new(request.stdout()))?;
            let child = spawn_child(request.child()).map_err(SpawnFailure::into_error)?;
            Ok::<_, Error>((child, writer))
        })?;
        let CancellationAdmission::Started {
            started: (mut child, writer),
            registration: _registration,
        } = admission
        else {
            return Ok(ChildExecution::Cancelled(
                ArtifactCancellation::before_start(request.clone(), self.used_bytes()),
            ));
        };
        artifact_lifecycle_result(request.child(), take_pipes(&mut child)).and_then(
            |(stdout, stderr)| {
                let owned = drain_owned_child_with_notices(
                    &mut child,
                    stdout,
                    stderr,
                    move |stdout_reader, notifier| {
                        drain_artifact(stdout_reader, writer, request, &self.budget, notifier)
                    },
                    drain_artifact_stderr,
                    sender,
                    &receiver,
                );
                finish_artifact_child(request, owned.drained).map(|result| match owned.resolution {
                    ChildResolution::Completed => ChildExecution::Completed(result),
                    ChildResolution::Cancelled => {
                        ChildExecution::Cancelled(ArtifactCancellation::from_reaped(
                            request.clone(),
                            result,
                            self.used_bytes(),
                        ))
                    }
                })
            },
        )
    }

    /// Runs one generated request while preserving exact cancellation evidence.
    ///
    /// Registration precedes setup and spawn. Cancellation of an admitted
    /// child uses the sole owned lifecycle to stop, reap, join both drains,
    /// and retain any descriptor-authorized partial artifact.
    ///
    /// # Errors
    ///
    /// Returns the same setup, child, or artifact refusal as ordinary
    /// generated execution. A pre-start cancellation still consumes and
    /// validates the one-shot root-bound request without creating a path or
    /// mutating the aggregate budget.
    #[cfg(unix)]
    #[inline]
    #[expect(
        clippy::return_and_then,
        reason = "the success closure retains generated-parent authority through finalization"
    )]
    pub(crate) fn execute_generated_cancellable(
        &self,
        request: GeneratedArtifactRequest,
        cancellation: &Cancellation,
    ) -> Result<ChildExecution<GeneratedArtifactResult, GeneratedArtifactCancellation>, Error> {
        let output = self.validate_generated_cancellation_request(&request)?;
        let (sender, receiver) = mpsc::channel::<DrainMessage>();
        let admission = cancellation.admit(sender.clone(), || {
            let (prepared, child_parent) = self
                .root
                .prepare_generated(&output, request.parent)
                .map_err(|cause| generated_artifact_setup_error(&request, cause))?;
            let child = match spawn_child(request.child()) {
                Ok(child) => child,
                Err(cause) => {
                    return Err(finish_generated_never_started(
                        prepared,
                        request.clone(),
                        cause,
                    ));
                }
            };
            Ok::<_, Error>((
                child,
                prepared.commit_started_with_child_parent(child_parent),
            ))
        })?;
        let CancellationAdmission::Started {
            started: (mut child, mut started_parent),
            registration: _registration,
        } = admission
        else {
            return Ok(ChildExecution::Cancelled(
                GeneratedArtifactCancellation::before_start(request, self.used_bytes()),
            ));
        };
        let drained =
            drain_cancellable_captured_child(&mut child, request.child(), sender, &receiver);
        finish_generated_cancellable_drain(&request, drained).and_then(|(result, resolution)| {
            match resolution {
                ChildResolution::Completed => {
                    let artifact = finish_generated_artifact(
                        &mut started_parent,
                        &output,
                        request.limit(),
                        &self.budget,
                    )
                    .map_err(|cause| generated_artifact_error(&request, cause, &result))?;
                    drop(started_parent);
                    Ok(ChildExecution::Completed(GeneratedArtifactResult {
                        request,
                        child: result,
                        artifact,
                    }))
                }
                ChildResolution::Cancelled => {
                    let partial = finish_cancelled_generated_artifact(
                        &mut started_parent,
                        &output,
                        request.limit(),
                        &self.budget,
                    )
                    .map_err(|cause| generated_artifact_error(&request, cause, &result))?;
                    drop(started_parent);
                    Ok(ChildExecution::Cancelled(
                        GeneratedArtifactCancellation::from_reaped(
                            request,
                            result,
                            partial,
                            self.used_bytes(),
                        ),
                    ))
                }
            }
        })
    }

    /// Runs one generated-artifact child and reopens its exact output through
    /// this executor's retained root authority.
    ///
    /// The exact child may create and write only its designated leaf; it must
    /// not replace the root, parent chain, or leaf identity. Every unrelated
    /// same-UID namespace or content actor must remain quiescent throughout.
    /// After the child is reaped, all actors must remain quiescent through
    /// verification and immediate retained-reader consumption. The returned
    /// descriptor proves stable object identity, not perpetual content
    /// immutability or same-inode, same-size mutation detection.
    ///
    /// # Errors
    ///
    /// Returns a setup refusal before spawn for a consumed, foreign, stale,
    /// or invalid request. Every post-start refusal retains its exact request.
    /// A refusal that constructs [`ChildResult`] retains it; an ordinary
    /// evidence refusal retains its typed cause without fabricating a result.
    #[cfg(unix)]
    #[inline]
    pub fn execute_generated(
        &self,
        request: GeneratedArtifactRequest,
    ) -> Result<GeneratedArtifactResult, Error> {
        self.execute_generated_with(request, Box::new(execute_captured_child_state))
    }

    /// Runs one generated request through an explicit closed child state.
    fn execute_generated_with(
        &self,
        request: GeneratedArtifactRequest,
        execute_child: GeneratedChildExecution<'_>,
    ) -> Result<GeneratedArtifactResult, Error> {
        if !request.consume() {
            return Err(generated_artifact_setup_error(
                &request,
                ArtifactCause::ConsumedRequest {
                    path: request.output().path().to_path_buf(),
                },
            ));
        }
        let output = request.output().clone();
        let (prepared, child_parent) = self
            .root
            .prepare_generated(&output, request.parent)
            .map_err(|cause| generated_artifact_setup_error(&request, cause))?;
        let child = match execute_child(request.child()) {
            GeneratedChildState::NeverStarted(cause) => {
                return Err(finish_generated_never_started(prepared, request, cause));
            }
            GeneratedChildState::StartedAndQuiescent(Err(cause)) => {
                let started = prepared.commit_started_with_child_parent(child_parent);
                drop(started);
                return Err(generated_artifact_child_error(request, cause));
            }
            GeneratedChildState::StartedAndQuiescent(Ok(child)) => child,
        };
        let mut started = prepared.commit_started_with_child_parent(child_parent);
        let artifact = finish_generated_artifact(
            &mut started,
            request.output(),
            request.limit(),
            &self.budget,
        )
        .map_err(|cause| generated_artifact_error(&request, cause, &child))?;
        drop(started);
        Ok(GeneratedArtifactResult {
            request,
            child,
            artifact,
        })
    }

    /// Refuses generated execution off Unix rather than weakening descriptor
    /// confinement.
    #[cfg(not(unix))]
    #[inline]
    pub fn execute_generated(
        &self,
        request: GeneratedArtifactRequest,
    ) -> Result<GeneratedArtifactResult, Error> {
        let cause = if request.consume() {
            ArtifactCause::UnsupportedPlatform {
                operation: "execute generated artifact",
            }
        } else {
            ArtifactCause::ConsumedRequest {
                path: request.output().path().to_path_buf(),
            }
        };
        Err(generated_artifact_setup_error(&request, cause))
    }

    /// Refuses generated execution off Unix rather than weakening descriptor
    /// confinement, even when cancellation was requested.
    #[cfg(not(unix))]
    #[inline]
    pub(crate) fn execute_generated_cancellable(
        &self,
        request: GeneratedArtifactRequest,
        _cancellation: &Cancellation,
    ) -> Result<ChildExecution<GeneratedArtifactResult, GeneratedArtifactCancellation>, Error> {
        self.execute_generated(request)
            .map(ChildExecution::Completed)
    }

    /// Refuses streamed artifact setup off Unix without weakening confinement.
    #[cfg(not(unix))]
    pub(crate) fn execute_artifact_cancellable(
        &self,
        request: &ArtifactRequest,
        cancellation: &Cancellation,
    ) -> Result<ChildExecution<ArtifactResult, ArtifactCancellation>, Error> {
        if cancellation.requested() && self.owns(request.stdout()) {
            return Ok(ChildExecution::Cancelled(
                ArtifactCancellation::before_start(request.clone(), self.used_bytes()),
            ));
        }
        self.execute_artifact(request)
            .map(ChildExecution::Completed)
    }
}

impl Executor for ProcessArtifactExecutor {
    #[inline]
    fn execute(&self, request: &ChildRequest) -> Result<ChildResult, Error> {
        ProcessExecutor.execute(request)
    }

    #[inline]
    fn execute_cancellable(
        &self,
        request: &ChildRequest,
        cancellation: &Cancellation,
    ) -> Result<CancellableChildExecution, Error> {
        default_execute_cancellable(self, request, cancellation)
    }
}

impl ArtifactExecutor for ProcessArtifactExecutor {
    #[inline]
    fn execute_artifact(&self, request: &ArtifactRequest) -> Result<ArtifactResult, Error> {
        let writer =
            self.root
                .create_new(request.stdout())
                .map_err(|cause| Error::ArtifactSetup {
                    request: Box::new(request.clone()),
                    cause,
                })?;
        execute_owned_child(
            request.child(),
            Box::new(move |stdout, notifier| {
                drain_artifact(stdout, writer, request, &self.budget, notifier)
            }),
            Box::new(drain_artifact_stderr),
            Box::new(|_child_request, drained| finish_artifact_child(request, drained)),
        )
    }
}

/// Binds one pre-spawn generated refusal without fabricating child evidence.
fn generated_artifact_setup_error(
    request: &GeneratedArtifactRequest,
    cause: ArtifactCause,
) -> Error {
    Error::GeneratedArtifactSetup {
        request: Box::new(request.clone()),
        cause,
    }
}

/// Rolls back never-started setup and retains every refusal without child
/// evidence.
#[cfg(unix)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "consuming the prepared authority makes rollback run exactly once"
)]
fn finish_generated_never_started(
    prepared: PreparedArtifactParent<'_>,
    request: GeneratedArtifactRequest,
    cause: SpawnFailure,
) -> Error {
    Error::GeneratedArtifactSpawn {
        failure: Box::new(GeneratedArtifactSpawnFailure {
            request,
            cause,
            rollback_refusals: prepared.rollback_refusals(),
        }),
    }
}

/// Binds one exact post-start ordinary refusal to the generated request.
#[cfg(unix)]
fn generated_artifact_child_error(
    request: GeneratedArtifactRequest,
    cause: OrdinaryChildFailure,
) -> Error {
    Error::GeneratedArtifactChild {
        failure: Box::new(GeneratedArtifactChildFailure {
            request,
            cause: Box::new(cause.into_error()),
        }),
    }
}

/// Binds one post-spawn generated refusal to its exact reaped child.
#[cfg(unix)]
fn generated_artifact_error(
    request: &GeneratedArtifactRequest,
    cause: ArtifactCause,
    child: &ChildResult,
) -> Error {
    Error::GeneratedArtifact {
        failure: Box::new(GeneratedArtifactFailure {
            request: request.clone(),
            cause,
            child: child.clone(),
        }),
    }
}

/// Reopens and verifies one generated artifact with no test transition.
#[cfg(unix)]
fn finish_generated_artifact(
    prepared: &mut StartedGeneratedParent<'_>,
    output: &OwnedArtifactPath,
    limit: NonZeroU64,
    budget: &ArtifactBudget,
) -> Result<CompleteArtifact, ArtifactCause> {
    finish_generated_artifact_with_transition(prepared, output, limit, budget, Box::new(|_file| {}))
}

/// Reopens and independently re-verifies one generated artifact.
///
/// The transition is a private deterministic seam for proving that descriptor
/// size or identity drift refunds the still-affine aggregate reservation.
#[cfg(unix)]
fn finish_generated_artifact_with_transition(
    prepared: &mut StartedGeneratedParent<'_>,
    output: &OwnedArtifactPath,
    limit: NonZeroU64,
    budget: &ArtifactBudget,
    transition: Box<dyn FnOnce(&mut File) + '_>,
) -> Result<CompleteArtifact, ArtifactCause> {
    finish_generated_artifact_with_operations(
        prepared,
        output,
        limit,
        budget,
        transition,
        &mut SystemGeneratedArtifactOperations,
    )
}

/// Finalizes one generated artifact through injectable descriptor operations.
fn finish_generated_artifact_with_operations(
    prepared: &mut StartedGeneratedParent<'_>,
    output: &OwnedArtifactPath,
    limit: NonZeroU64,
    budget: &ArtifactBudget,
    transition: Box<dyn FnOnce(&mut File) + '_>,
    operations: &mut dyn GeneratedArtifactOperations,
) -> Result<CompleteArtifact, ArtifactCause> {
    prepared.open_child_parent()?;
    let (opened_file, snapshot) = prepared.prepared.open_generated_leaf_with(operations)?;
    let (verified_file, total_bytes) = verify_opened_generated_artifact_with_operations(
        prepared,
        output,
        limit,
        budget,
        (opened_file, snapshot),
        transition,
        operations,
    )?;
    Ok(CompleteArtifact::new(
        output.clone(),
        total_bytes,
        verified_file,
    ))
}

/// Verifies and retains a cancelled child's optional generated prefix.
#[cfg(unix)]
#[expect(
    clippy::return_and_then,
    reason = "the success closure keeps descriptor operations affine through verification"
)]
fn finish_cancelled_generated_artifact(
    prepared: &mut StartedGeneratedParent<'_>,
    output: &OwnedArtifactPath,
    limit: NonZeroU64,
    budget: &ArtifactBudget,
) -> Result<Option<RetainedPartialArtifact>, ArtifactCause> {
    let mut operations = SystemGeneratedArtifactOperations;
    if !prepared.open_optional_child_parent()? {
        return Ok(None);
    }
    prepared
        .prepared
        .open_optional_generated_leaf_with(&mut operations)
        .and_then(|opened| {
            let Some((opened_file, snapshot)) = opened else {
                return Ok(None);
            };
            let (verified_file, total_bytes) = verify_opened_generated_artifact_with_operations(
                prepared,
                output,
                limit,
                budget,
                (opened_file, snapshot),
                Box::new(|_file| {}),
                &mut operations,
            )?;
            Ok(Some(RetainedPartialArtifact {
                evidence: PartialArtifact::new(output.clone(), total_bytes),
                reader: verified_file,
            }))
        })
}

/// Revalidates one opened generated descriptor and commits its exact charge.
#[cfg(unix)]
fn verify_opened_generated_artifact_with_operations(
    prepared: &StartedGeneratedParent<'_>,
    output: &OwnedArtifactPath,
    limit: NonZeroU64,
    budget: &ArtifactBudget,
    opened: (File, GeneratedArtifactSnapshot),
    transition: Box<dyn FnOnce(&mut File) + '_>,
    operations: &mut dyn GeneratedArtifactOperations,
) -> Result<(File, u64), ArtifactCause> {
    let (mut file, snapshot) = opened;
    if snapshot.total_bytes > limit.get() {
        return Err(ArtifactCause::Limit {
            limit: limit.get(),
            observed: Some(snapshot.total_bytes),
        });
    }
    let mut reservation = budget.reserve(snapshot.total_bytes)?;
    operations
        .rewind_initial(&mut file)
        .map_err(|source| ArtifactCause::Io {
            operation: "rewind generated artifact",
            detail: source.to_string(),
        })?;
    transition(&mut file);
    operations.revalidate(&prepared.prepared)?;
    operations.verify_flags(&file, output.path())?;
    let final_stat = operations
        .inspect_descriptor(&file)
        .map_err(|source| ArtifactCause::Io {
            operation: "reinspect generated artifact descriptor",
            detail: source.to_string(),
        })?;
    verify_leaf(output.path(), &final_stat, snapshot.identity)?;
    let final_size = generated_artifact_size(output.path(), &final_stat)?;
    if final_size != snapshot.total_bytes {
        return Err(ArtifactCause::SizeChanged {
            path: output.path().to_path_buf(),
            expected: snapshot.total_bytes,
            actual: final_size,
        });
    }
    operations
        .rewind_final(&mut file)
        .map_err(|source| ArtifactCause::Io {
            operation: "rewind verified generated artifact",
            detail: source.to_string(),
        })?;
    reservation.commit(snapshot.total_bytes);
    Ok((file, snapshot.total_bytes))
}

/// One successfully streamed artifact and its still-open authority.
#[derive(Debug)]
struct DrainedArtifact {
    /// The exact written and child-observed byte counts.
    progress: StreamProgress,
    /// The create-new descriptor used by the stream.
    file: File,
}

/// One refused artifact stream and its still-open authority.
#[derive(Debug)]
struct RefusedArtifact {
    /// The exact stream cause and written/observed byte counts.
    failure: StreamFailure,
    /// The create-new descriptor used by the stream.
    file: File,
}

/// Streams one child pipe into its create-new artifact descriptor.
fn drain_artifact(
    stdout: &mut ChildStdout,
    mut file: File,
    request: &ArtifactRequest,
    budget: &ArtifactBudget,
    notifier: &mut DrainNotifier,
) -> Result<DrainedArtifact, RefusedArtifact> {
    match stream_artifact_exact(stdout, &mut file, request, budget, notifier) {
        Ok(progress) => Ok(DrainedArtifact { progress, file }),
        Err(failure) => Err(RefusedArtifact { failure, file }),
    }
}

/// Drains one artifact child's diagnostic stream to an exact EOF total.
fn drain_artifact_stderr(
    stderr: &mut ChildStderr,
    notifier: &mut DrainNotifier,
) -> Result<Capture, DrainFailure> {
    drain_artifact_capture(stderr, notifier)
}

/// The shared invocation-wide allowance for complete artifacts.
#[derive(Debug)]
struct ArtifactBudget {
    /// The greatest aggregate byte count.
    limit: NonZeroU64,
    /// Bytes reserved by complete-artifact streams so far.
    used: AtomicU64,
}

impl ArtifactBudget {
    /// Starts one empty aggregate budget.
    #[inline]
    const fn new(limit: NonZeroU64) -> Self {
        Self {
            limit,
            used: AtomicU64::new(0),
        }
    }

    /// Atomically reserves one chunk across every concurrent stream.
    fn reserve(&self, bytes: u64) -> Result<ArtifactReservation<'_>, ArtifactCause> {
        let limit = self.limit.get();
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current.checked_add(bytes).filter(|next| *next <= limit)
            })
            .map(|_previous| ArtifactReservation {
                budget: self,
                unwritten_bytes: bytes,
            })
            .map_err(|current| ArtifactCause::AggregateLimit {
                limit,
                observed: current.checked_add(bytes),
            })
    }
}

/// One affine aggregate reservation released only for unwritten bytes.
#[derive(Debug)]
struct ArtifactReservation<'budget> {
    /// The invocation-wide budget that owns this reservation.
    budget: &'budget ArtifactBudget,
    /// Reserved bytes not yet proven written.
    unwritten_bytes: u64,
}

impl ArtifactReservation<'_> {
    /// Converts part of this reservation into a written-byte charge.
    #[expect(
        clippy::expect_used,
        reason = "the writer count was already bounded by the reserved slice"
    )]
    const fn commit(&mut self, written: u64) {
        self.unwritten_bytes = self
            .unwritten_bytes
            .checked_sub(written)
            .expect("validated writes cannot exceed their reservation");
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "Drop requires only the reservation refund transition"
)]
impl Drop for ArtifactReservation<'_> {
    fn drop(&mut self) {
        if self.unwritten_bytes != 0 {
            self.budget
                .used
                .fetch_sub(self.unwritten_bytes, Ordering::AcqRel);
        }
    }
}

/// Exact child-observed and artifact-written progress for one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamProgress {
    /// Bytes successfully written to the retained artifact descriptor.
    written_bytes: u64,
    /// Bytes returned by conforming child-stream reads.
    observed_bytes: u64,
}

impl StreamProgress {
    /// Starts a stream before any child bytes are observed.
    const EMPTY: Self = Self {
        written_bytes: 0,
        observed_bytes: 0,
    };
}

/// One streaming refusal plus exact written and observed progress.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamFailure {
    /// The typed primary refusal.
    cause: ArtifactCause,
    /// Exact progress before refusal.
    progress: StreamProgress,
}

/// Streams one complete output while enforcing both artifact bounds.
fn stream_artifact(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    request: &ArtifactRequest,
    budget: &ArtifactBudget,
) -> Result<StreamProgress, StreamFailure> {
    stream_artifact_from(reader, writer, request, budget, StreamProgress::EMPTY)
}

/// Streams from one explicitly accounted artifact progress state.
fn stream_artifact_from(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    request: &ArtifactRequest,
    budget: &ArtifactBudget,
    mut progress: StreamProgress,
) -> Result<StreamProgress, StreamFailure> {
    let mut buffer: [u8; 16 * 1024] = [0; 16 * 1024];
    loop {
        let limit = request.limit().get();
        let remaining = limit
            .checked_sub(progress.written_bytes)
            .ok_or(StreamFailure {
                cause: ArtifactCause::Limit {
                    limit,
                    observed: Some(progress.observed_bytes),
                },
                progress,
            })?;
        let read_limit = remaining
            .checked_add(1)
            .and_then(|value| usize::try_from(value).ok())
            .map_or(buffer.len(), |value| value.min(buffer.len()));
        let (input, _unused) = buffer.split_at_mut(read_limit);
        let length = loop {
            match reader.read(input) {
                Ok(length) => break length,
                Err(source) if source.kind() == io::ErrorKind::Interrupted => {}
                Err(source) => return Err(stream_io("read", &source, progress)),
            }
        };
        if length == 0 {
            break;
        }
        let (chunk, chunk_bytes) = artifact_chunk(input, length, limit, progress)?;
        let bytes = u64::from(chunk_bytes);
        let observed = progress.observed_bytes.checked_add(bytes);
        progress.observed_bytes = observed.ok_or(StreamFailure {
            cause: ArtifactCause::Limit {
                limit,
                observed: None,
            },
            progress,
        })?;
        let accepted_bytes = bytes.min(remaining);
        let accepted = usize::from(chunk_bytes.min(u16::try_from(remaining).unwrap_or(u16::MAX)));
        if accepted != 0 {
            let mut reservation = budget
                .reserve(accepted_bytes)
                .map_err(|cause| StreamFailure { cause, progress })?;
            let (accepted_chunk, _refused) = chunk.split_at(accepted);
            write_chunk(writer, accepted_chunk, &mut progress, &mut reservation)?;
        }
        if bytes > remaining {
            return Err(StreamFailure {
                cause: ArtifactCause::Limit { limit, observed },
                progress,
            });
        }
    }
    writer
        .flush()
        .map_err(|source| stream_io("flush", &source, progress))?;
    Ok(progress)
}

/// Streams until the first refusal, then proves the exact child total at EOF.
fn stream_artifact_exact(
    reader: &mut impl Read,
    writer: &mut impl Write,
    request: &ArtifactRequest,
    budget: &ArtifactBudget,
    notifier: &mut DrainNotifier,
) -> Result<StreamProgress, StreamFailure> {
    match stream_artifact(reader, writer, request, budget) {
        Ok(progress) => Ok(progress),
        Err(mut failure) => {
            notifier.stop_requested();
            count_stream_tail(reader, &mut failure.progress.observed_bytes);
            Err(failure)
        }
    }
}

/// Counts a refused stream through EOF without writing or reserving bytes.
fn count_stream_tail(reader: &mut dyn Read, observed_bytes: &mut u64) {
    let mut buffer = [0; 16 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return,
            Ok(length) if length <= buffer.len() => {
                let bytes = u64::from(u16::try_from(length).unwrap_or(u16::MAX));
                *observed_bytes = observed_bytes
                    .checked_add(bytes)
                    .unwrap_or_else(|| fail_stop_stream());
            }
            Ok(_length) => retry_stream_tail(),
            Err(source) if source.kind() == io::ErrorKind::Interrupted => {}
            Err(_source) => retry_stream_tail(),
        }
    }
}

/// Backs off after a refused tail read while retaining stream authority.
fn retry_stream_tail() {
    thread::sleep(WAIT_RETRY_BACKOFF);
}

/// Retains a stream forever when its exact byte total is unrepresentable.
#[cfg(test)]
static STREAM_FAIL_STOP_ENTERED: AtomicBool = AtomicBool::new(false);

/// Retains a stream forever when its exact byte total is unrepresentable.
fn fail_stop_stream() -> ! {
    #[cfg(test)]
    STREAM_FAIL_STOP_ENTERED.store(true, Ordering::Release);
    loop {
        thread::park();
    }
}

/// Validates one reader length and converts its bounded chunk size.
fn artifact_chunk(
    buffer: &[u8],
    length: usize,
    limit: u64,
    progress: StreamProgress,
) -> Result<(&[u8], u16), StreamFailure> {
    let chunk = buffer.get(..length).ok_or_else(|| StreamFailure {
        cause: ArtifactCause::Io {
            operation: "read",
            detail: "the reader returned more bytes than its offered buffer holds".to_owned(),
        },
        progress,
    })?;
    let bytes = u16::try_from(chunk.len()).map_err(|_source| StreamFailure {
        cause: ArtifactCause::Limit {
            limit,
            observed: None,
        },
        progress,
    })?;
    Ok((chunk, bytes))
}

/// Writes one chunk while retaining the exact successful byte count.
fn write_chunk(
    writer: &mut dyn Write,
    mut remaining: &[u8],
    progress: &mut StreamProgress,
    reservation: &mut ArtifactReservation<'_>,
) -> Result<(), StreamFailure> {
    while !remaining.is_empty() {
        let written = writer
            .write(remaining)
            .map_err(|source| stream_io("write", &source, *progress))?;
        if written == 0 {
            return Err(StreamFailure {
                cause: ArtifactCause::Io {
                    operation: "write",
                    detail: "the writer accepted zero bytes".to_owned(),
                },
                progress: *progress,
            });
        }
        let Some(next_remaining) = remaining.get(written..) else {
            return Err(StreamFailure {
                cause: ArtifactCause::Io {
                    operation: "write",
                    detail: "the writer reported more bytes than it received".to_owned(),
                },
                progress: *progress,
            });
        };
        let bytes = u16::try_from(written)
            .map(u64::from)
            .map_err(|_source| StreamFailure {
                cause: ArtifactCause::Limit {
                    limit: u64::MAX,
                    observed: None,
                },
                progress: *progress,
            })?;
        progress.written_bytes =
            progress
                .written_bytes
                .checked_add(bytes)
                .ok_or(StreamFailure {
                    cause: ArtifactCause::Limit {
                        limit: u64::MAX,
                        observed: None,
                    },
                    progress: *progress,
                })?;
        reservation.commit(bytes);
        remaining = next_remaining;
    }
    Ok(())
}

/// One typed stream input/output refusal at an exact partial count.
fn stream_io(
    operation: &'static str,
    source: &io::Error,
    progress: StreamProgress,
) -> StreamFailure {
    StreamFailure {
        cause: ArtifactCause::Io {
            operation,
            detail: source.to_string(),
        },
        progress,
    }
}

/// One owned standard-output drain operation.
type StdoutDrain<'operation, Output, Failure> = Box<
    dyn FnOnce(&mut ChildStdout, &mut DrainNotifier) -> Result<Output, Failure> + Send + 'operation,
>;

/// One owned standard-error drain operation.
type StderrDrain<'operation> = Box<
    dyn FnOnce(&mut ChildStderr, &mut DrainNotifier) -> Result<Capture, DrainFailure>
        + Send
        + 'operation,
>;

/// One fully reaped child projection.
type ChildFinisher<'operation, Stdout, Failure, Output> = Box<
    dyn FnOnce(&ChildRequest, DrainedChild<Stdout, Failure>) -> Result<Output, Error> + 'operation,
>;

/// Runs one real child with an explicit standard-output retention
/// bound and the ordinary diagnostic bound on standard error.
fn execute_with_stdout_limit(
    request: &ChildRequest,
    stdout_limit: usize,
) -> Result<ChildResult, Error> {
    match execute_captured_child_state_with_limit(request, stdout_limit) {
        GeneratedChildState::NeverStarted(failure) => Err(failure.into_error()),
        GeneratedChildState::StartedAndQuiescent(result) => {
            result.map_err(OrdinaryChildFailure::into_error)
        }
    }
}

/// Runs one real ordinary child under the shared owned cancellation token.
#[expect(
    clippy::return_and_then,
    reason = "the success closure retains child ownership from pipe acquisition through reap"
)]
fn execute_process_cancellable(
    request: &ChildRequest,
    cancellation: &Cancellation,
) -> Result<ChildExecution<ChildResult, CancelledChild>, Error> {
    let (sender, receiver) = mpsc::channel::<DrainMessage>();
    let admission = cancellation
        .admit(sender.clone(), || spawn_child(request))
        .map_err(SpawnFailure::into_error)?;
    let CancellationAdmission::Started {
        started: mut child,
        registration: _registration,
    } = admission
    else {
        return Ok(ChildExecution::Cancelled(CancelledChild::before_start(
            request.clone(),
        )));
    };
    process_child_pipes(request, take_pipes(&mut child)).and_then(|(stdout_pipe, stderr_pipe)| {
        let owned = drain_owned_child_with_notices(
            &mut child,
            stdout_pipe,
            stderr_pipe,
            move |stdout_reader, _notifier| {
                drain_capture_with_limit(stdout_reader, request.stdout_capture.limit())
            },
            |stderr_reader, _notifier| drain_capture(stderr_reader),
            sender,
            &receiver,
        );
        finish_captured_child(request, owned.drained)
            .map_err(OrdinaryChildFailure::into_error)
            .map(|result| match owned.resolution {
                ChildResolution::Completed => ChildExecution::Completed(result),
                ChildResolution::Cancelled => {
                    ChildExecution::Cancelled(CancelledChild::from_reaped(request.clone(), result))
                }
            })
    })
}

/// Adapts one owned child's required output pipes into process evidence.
fn process_child_pipes(
    request: &ChildRequest,
    pipes: Result<(ChildStdout, ChildStderr), LifecycleFailure>,
) -> Result<(ChildStdout, ChildStderr), Error> {
    pipes.map_err(|failure| lifecycle_error(request, failure))
}

/// Projects one generated child's owned drain into exact reaped evidence.
fn finish_generated_cancellable_drain(
    request: &GeneratedArtifactRequest,
    drained: Result<OwnedChildDrain, LifecycleFailure>,
) -> Result<(ChildResult, ChildResolution), Error> {
    let owned = drained.map_err(|failure| {
        generated_artifact_child_error(
            request.clone(),
            ordinary_lifecycle_failure(request.child(), failure),
        )
    })?;
    let result = finish_captured_child(request.child(), owned.drained)
        .map_err(|cause| generated_artifact_child_error(request.clone(), cause))?;
    Ok((result, owned.resolution))
}

/// Runs one admitted captured child through the sole owned lifecycle.
fn drain_cancellable_captured_child(
    child: &mut Child,
    request: &ChildRequest,
    sender: mpsc::Sender<DrainMessage>,
    receiver: &mpsc::Receiver<DrainMessage>,
) -> Result<OwnedChildDrain, LifecycleFailure> {
    let (stdout_pipe, stderr_pipe) = take_pipes(child)?;
    Ok(drain_owned_child_with_notices(
        child,
        stdout_pipe,
        stderr_pipe,
        move |stdout_reader, _notifier| {
            drain_capture_with_limit(stdout_reader, request.stdout_capture.limit())
        },
        |stderr_reader, _notifier| drain_capture(stderr_reader),
        sender,
        receiver,
    ))
}

/// Whether an exact configured child never started or became quiescent.
#[derive(Debug)]
enum GeneratedChildState<Output> {
    /// `Command::spawn` refused before any child authority existed.
    NeverStarted(SpawnFailure),
    /// A child started, was constructively reaped, and both drains joined.
    StartedAndQuiescent(Result<Output, OrdinaryChildFailure>),
}

/// Runs the ordinary capture lifecycle while preserving the spawn boundary.
fn execute_captured_child_state(request: &ChildRequest) -> GeneratedChildState<ChildResult> {
    execute_captured_child_state_with_limit(request, request.stdout_capture.limit())
}

/// Runs ordinary capture with one explicit stdout bound and closed state.
fn execute_captured_child_state_with_limit(
    request: &ChildRequest,
    stdout_limit: usize,
) -> GeneratedChildState<ChildResult> {
    let mut child = match spawn_child(request) {
        Ok(child) => child,
        Err(failure) => return GeneratedChildState::NeverStarted(failure),
    };
    execute_started_captured_child(&mut child, request, stdout_limit)
}

/// Drains one already-started captured child into its closed generated state.
fn execute_started_captured_child(
    child: &mut Child,
    request: &ChildRequest,
    stdout_limit: usize,
) -> GeneratedChildState<ChildResult> {
    let (stdout_pipe, stderr_pipe) = match take_pipes(child) {
        Ok(pipes) => pipes,
        Err(failure) => {
            return GeneratedChildState::StartedAndQuiescent(Err(ordinary_lifecycle_failure(
                request, failure,
            )));
        }
    };
    let drain_stdout: StdoutDrain<'_, Capture, DrainFailure> = Box::new(
        move |stdout_reader: &mut ChildStdout, _notifier: &mut DrainNotifier| {
            drain_capture_with_limit(stdout_reader, stdout_limit)
        },
    );
    let drain_stderr: StderrDrain<'_> = Box::new(
        |stderr_reader: &mut ChildStderr, _notifier: &mut DrainNotifier| {
            drain_capture(stderr_reader)
        },
    );
    let drained = drain_owned_child(child, stdout_pipe, stderr_pipe, drain_stdout, drain_stderr);
    GeneratedChildState::StartedAndQuiescent(finish_captured_child(request, drained))
}

/// Configures and starts one exact child, preserving the only never-started
/// boundary.
fn spawn_child(request: &ChildRequest) -> Result<Child, SpawnFailure> {
    let mut command = Command::new(&request.program);
    command
        .args(&request.arguments)
        .current_dir(&request.directory);
    for variable in REMOVED_VARIABLES {
        command.env_remove(variable);
    }
    for (name, value) in &request.environment {
        command.env(name, value);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command
        .spawn()
        .map_err(|source| SpawnFailure::new(request.rendered(), source.to_string()))
}

/// Runs one owned child through the sole command, drain, reap, and
/// projection lifecycle.
fn execute_owned_child<'operation, Stdout, StdoutFailure, Output>(
    request: &'operation ChildRequest,
    drain_stdout: StdoutDrain<'operation, Stdout, StdoutFailure>,
    drain_stderr: StderrDrain<'operation>,
    finish: ChildFinisher<'operation, Stdout, StdoutFailure, Output>,
) -> Result<Output, Error>
where
    Stdout: Send,
    StdoutFailure: Send,
{
    let mut child = spawn_child(request).map_err(SpawnFailure::into_error)?;
    drain_started_owned_child(&mut child, request, drain_stdout, drain_stderr, finish)
}

/// Drains and reaps one already-started child through the generic lifecycle.
fn drain_started_owned_child<'operation, Stdout, StdoutFailure, Output>(
    child: &mut Child,
    request: &'operation ChildRequest,
    drain_stdout: StdoutDrain<'operation, Stdout, StdoutFailure>,
    drain_stderr: StderrDrain<'operation>,
    finish: ChildFinisher<'operation, Stdout, StdoutFailure, Output>,
) -> Result<Output, Error>
where
    Stdout: Send,
    StdoutFailure: Send,
{
    let (stdout, stderr) = match take_pipes(child) {
        Ok(pipes) => pipes,
        Err(failure) => return Err(lifecycle_error(request, failure)),
    };
    finish(
        request,
        drain_owned_child(child, stdout, stderr, drain_stdout, drain_stderr),
    )
}

/// Takes the two handles promised by one piped command while retaining
/// ownership long enough to stop and reap a broken child invariant.
fn take_pipes(child: &mut Child) -> Result<(ChildStdout, ChildStderr), LifecycleFailure> {
    let Some(stdout) = child.stdout.take() else {
        return Err(fail_started_child(
            child,
            "open stdout pipe",
            "the piped child returned no standard output handle".to_owned(),
        ));
    };
    let Some(stderr) = child.stderr.take() else {
        return Err(fail_started_child(
            child,
            "open stderr pipe",
            "the piped child returned no standard error handle".to_owned(),
        ));
    };
    Ok((stdout, stderr))
}

/// The identity of one owned child pipe worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainStream {
    /// The standard-output worker.
    Stdout,
    /// The standard-error worker.
    Stderr,
}

/// The sole lifecycle notice emitted by one owned drain worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainMessage {
    /// The worker proved EOF without a refusal.
    Completed(DrainStream),
    /// The worker retained a refusal and requested prompt child stop.
    StopRequested(DrainStream),
    /// The worker retained a panic and requested prompt child stop.
    Panicked(DrainStream),
    /// The shared scheduler token requested this exact owned child stop.
    CancellationRequested,
}

impl DrainMessage {
    /// Whether this notice requires the shared child-stop transition.
    const fn requests_stop(self) -> bool {
        matches!(self, Self::StopRequested(_) | Self::Panicked(_))
    }
}

/// One affine sender that emits exactly one notice for its drain worker.
struct DrainNotifier {
    /// The exact worker identity.
    stream: DrainStream,
    /// The parent lifecycle receiver.
    sender: mpsc::Sender<DrainMessage>,
    /// Whether this worker already emitted its sole notice.
    sent: bool,
}

impl DrainNotifier {
    /// Binds one worker identity to the parent lifecycle receiver.
    const fn new(stream: DrainStream, sender: mpsc::Sender<DrainMessage>) -> Self {
        Self {
            stream,
            sender,
            sent: false,
        }
    }

    /// Requests prompt stop at the first retained stream refusal.
    fn stop_requested(&mut self) {
        self.send_once(DrainMessage::StopRequested(self.stream));
    }

    /// Completes the worker's notification from its retained terminal state.
    fn finish<Output, Failure>(&mut self, result: &thread::Result<Result<Output, Failure>>) {
        if self.sent {
            return;
        }
        let message = match result {
            Ok(Ok(_output)) => DrainMessage::Completed(self.stream),
            Ok(Err(_failure)) => DrainMessage::StopRequested(self.stream),
            Err(_payload) => DrainMessage::Panicked(self.stream),
        };
        self.send_once(message);
    }

    /// Emits the worker's sole message while the parent owns the receiver.
    fn send_once(&mut self, message: DrainMessage) {
        if self.sent {
            return;
        }
        self.sent = true;
        let _send_result = self.sender.send(message);
    }
}

/// One stream refusal with every exactly known bounded byte retained.
#[derive(Debug)]
struct DrainFailure {
    /// The exact read or count refusal.
    detail: String,
    /// The exact prefix and total known before refusal.
    partial: Capture,
}

/// Both joined drains plus the reaped child state.
struct DrainedChild<Stdout = Capture, StdoutFailure = DrainFailure> {
    /// The standard-output drain.
    stdout: thread::Result<Result<Stdout, StdoutFailure>>,
    /// The standard-error drain.
    stderr: thread::Result<Result<Capture, DrainFailure>>,
    /// The constructively reaped child and any recovered wait refusal.
    reaped: ReapedChild,
    /// The first lifecycle refusal outside either stream.
    lifecycle: Option<LifecycleFailure>,
}

/// Which policy transition owned one otherwise exact reaped child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildResolution {
    /// A real status was observed before cancellation was accepted.
    Completed,
    /// Cancellation was accepted while the owned child was still live.
    Cancelled,
}

/// One complete joined drain plus its exact completion policy transition.
struct OwnedChildDrain<Stdout = Capture, StdoutFailure = DrainFailure> {
    /// The unchanged joined and constructively reaped child evidence.
    drained: DrainedChild<Stdout, StdoutFailure>,
    /// The exact completion/cancellation winner.
    resolution: ChildResolution,
}

/// One exact status available only after a successful child wait.
#[derive(Debug)]
struct ReapedChild {
    /// The successfully reaped exit status.
    status: ExitStatus,
    /// The first wait refusal recovered before the successful reap.
    recovery_failure: Option<LifecycleFailure>,
}

/// The one allowed termination attempt for an owned child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopOnce {
    /// No termination signal has been attempted.
    Available,
    /// The sole termination attempt has been consumed.
    Spent,
}

impl StopOnce {
    /// Attempts termination once while retaining the first refusal.
    fn request(
        &mut self,
        child: &mut dyn ChildLifecycle,
        lifecycle: &mut Option<LifecycleFailure>,
        operation: &'static str,
    ) {
        if *self == Self::Spent {
            return;
        }
        *self = Self::Spent;
        if let Some(failure) = stop_failure(child.kill_child(), operation) {
            record_lifecycle(lifecycle, failure);
        }
    }
}

/// The private child operations required to prove one successful reap.
trait ChildLifecycle {
    /// Waits for and reaps the exact child.
    fn wait_child(&mut self) -> io::Result<ExitStatus>;

    /// Requests termination of the exact child.
    fn kill_child(&mut self) -> io::Result<()>;
}

/// The owned nonblocking status observation needed for cancellation races.
trait ObservedChildLifecycle: ChildLifecycle {
    /// Observes and reaps a naturally completed child without surrendering it.
    fn try_wait_child(&mut self) -> io::Result<ChildObservation>;
}

/// One exact nonblocking child status observation.
enum ChildObservation {
    /// The child exited with this constructively reaped status.
    Reaped(ReapedChild),
    /// The child was still running at the observation boundary.
    Running,
    /// The observation established no child status fact.
    Interrupted,
}

impl ChildLifecycle for Child {
    fn wait_child(&mut self) -> io::Result<ExitStatus> {
        self.wait()
    }

    fn kill_child(&mut self) -> io::Result<()> {
        self.kill()
    }
}

impl ObservedChildLifecycle for Child {
    fn try_wait_child(&mut self) -> io::Result<ChildObservation> {
        child_observation(self.try_wait())
    }
}

/// Classifies one raw nonblocking child status observation.
fn child_observation(result: io::Result<Option<ExitStatus>>) -> io::Result<ChildObservation> {
    match result {
        Ok(Some(status)) => Ok(ChildObservation::Reaped(ReapedChild {
            status,
            recovery_failure: None,
        })),
        Ok(None) => Ok(ChildObservation::Running),
        Err(source) if source.kind() == io::ErrorKind::Interrupted => {
            Ok(ChildObservation::Interrupted)
        }
        Err(source) => Err(source),
    }
}

/// The only safe transition after one refused wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitRefusal {
    /// Retry without recording a refusal or stopping the child.
    Interrupted,
    /// Stop at most once, back off, and retry until a real status exists.
    Recover,
    /// Retain the child forever because its exact status is irretrievable.
    FailStop,
}

/// Backoff between persistent wait refusals so fail-stop does not busy-spin.
const WAIT_RETRY_BACKOFF: Duration = Duration::from_millis(10);

/// One refusal while stopping, reaping, or joining the owned child.
#[derive(Debug)]
struct LifecycleFailure {
    /// The refused operation.
    operation: &'static str,
    /// The rendered failure.
    detail: String,
}

/// The one constructively reaped terminal state selected by the parent loop.
struct OwnedChildTerminal {
    /// The exact successfully reaped child.
    reaped: ReapedChild,
    /// The first lifecycle refusal outside the drain workers.
    lifecycle: Option<LifecycleFailure>,
    /// The exact natural-completion or cancellation winner.
    resolution: ChildResolution,
}

/// Drains both child pipes concurrently, then reaps and joins before
/// returning any evidence.
fn drain_owned_child<Stdout, StdoutFailure, StdoutReader, StderrReader>(
    child: &mut Child,
    stdout: StdoutReader,
    stderr: StderrReader,
    drain_stdout: impl FnOnce(&mut StdoutReader, &mut DrainNotifier) -> Result<Stdout, StdoutFailure>
    + Send,
    drain_stderr: impl FnOnce(&mut StderrReader, &mut DrainNotifier) -> Result<Capture, DrainFailure>
    + Send,
) -> DrainedChild<Stdout, StdoutFailure>
where
    Stdout: Send,
    StdoutFailure: Send,
    StdoutReader: Read + Send,
    StderrReader: Read + Send,
{
    let (sender, receiver) = mpsc::channel::<DrainMessage>();
    drain_owned_child_with_notices(
        child,
        stdout,
        stderr,
        drain_stdout,
        drain_stderr,
        sender,
        &receiver,
    )
    .drained
}

/// Runs the sole drain/reap/join lifecycle over an existing notice channel.
fn drain_owned_child_with_notices<Stdout, StdoutFailure, StdoutReader, StderrReader>(
    child: &mut Child,
    mut stdout: StdoutReader,
    mut stderr: StderrReader,
    drain_stdout: impl FnOnce(&mut StdoutReader, &mut DrainNotifier) -> Result<Stdout, StdoutFailure>
    + Send,
    drain_stderr: impl FnOnce(&mut StderrReader, &mut DrainNotifier) -> Result<Capture, DrainFailure>
    + Send,
    sender: mpsc::Sender<DrainMessage>,
    receiver: &mpsc::Receiver<DrainMessage>,
) -> OwnedChildDrain<Stdout, StdoutFailure>
where
    Stdout: Send,
    StdoutFailure: Send,
    StdoutReader: Read + Send,
    StderrReader: Read + Send,
{
    thread::scope(|scope| {
        let stdout_sender = sender.clone();
        let stdout_thread = scope.spawn(move || {
            let mut notifier = DrainNotifier::new(DrainStream::Stdout, stdout_sender);
            let result = catch_unwind(AssertUnwindSafe(|| {
                drain_stdout(&mut stdout, &mut notifier)
            }));
            notifier.finish(&result);
            result
        });
        let stderr_thread = scope.spawn(move || {
            let mut notifier = DrainNotifier::new(DrainStream::Stderr, sender);
            let result = catch_unwind(AssertUnwindSafe(|| {
                drain_stderr(&mut stderr, &mut notifier)
            }));
            notifier.finish(&result);
            result
        });

        let mut stop = StopOnce::Available;
        let terminal = receive_owned_child(child, receiver, &mut stop);
        let joined_stdout = flatten_drain_join(stdout_thread.join());
        let joined_stderr = flatten_drain_join(stderr_thread.join());
        OwnedChildDrain {
            drained: DrainedChild {
                stdout: joined_stdout,
                stderr: joined_stderr,
                reaped: terminal.reaped,
                lifecycle: terminal.lifecycle,
            },
            resolution: terminal.resolution,
        }
    })
}

/// Runs the captured-output drain through the generic owned-child lifecycle.
#[cfg(test)]
fn drain_child(
    child: &mut Child,
    stdout: impl Read + Send,
    stderr: impl Read + Send,
    stdout_limit: usize,
) -> DrainedChild {
    drain_owned_child(
        child,
        stdout,
        stderr,
        move |stdout_reader, _notifier| drain_capture_with_limit(stdout_reader, stdout_limit),
        |stderr_reader, _notifier| drain_capture(stderr_reader),
    )
}

/// Flattens the worker wrapper and drain panic states without changing payloads.
fn flatten_drain_join<Output, Failure>(
    joined: thread::Result<thread::Result<Result<Output, Failure>>>,
) -> thread::Result<Result<Output, Failure>> {
    match joined {
        Ok(result) => result,
        Err(payload) => Err(payload),
    }
}

/// Receives every owned-child notice and selects one exact terminal state.
fn receive_owned_child(
    child: &mut dyn ObservedChildLifecycle,
    receiver: &mpsc::Receiver<DrainMessage>,
    stop: &mut StopOnce,
) -> OwnedChildTerminal {
    let mut lifecycle = None;
    let mut stdout_terminal = false;
    let mut stderr_terminal = false;
    let mut reaped = None;
    let mut resolution = ChildResolution::Completed;
    let mut cancellation_pending = false;
    let completed_child = loop {
        if reaped.is_none() {
            record_child_observation(
                observe_child(child, stop, &mut lifecycle),
                child,
                stop,
                &mut lifecycle,
                &mut reaped,
                &mut resolution,
                &mut cancellation_pending,
            );
        }
        if stdout_terminal
            && stderr_terminal
            && let Some(completed) = reaped.take()
        {
            break completed;
        }
        let message = match receiver.recv_timeout(WAIT_RETRY_BACKOFF) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if stdout_terminal && stderr_terminal {
                    thread::sleep(WAIT_RETRY_BACKOFF);
                    continue;
                }
                record_lifecycle(
                    &mut lifecycle,
                    LifecycleFailure {
                        operation: "receive output drain",
                        detail: "the owned-child notice channel disconnected".to_owned(),
                    },
                );
                stop.request(child, &mut lifecycle, "kill child");
                stdout_terminal = true;
                stderr_terminal = true;
                continue;
            }
        };
        match message {
            DrainMessage::CancellationRequested => {
                if reaped.is_none() {
                    cancellation_pending = true;
                    record_child_observation(
                        observe_child(child, stop, &mut lifecycle),
                        child,
                        stop,
                        &mut lifecycle,
                        &mut reaped,
                        &mut resolution,
                        &mut cancellation_pending,
                    );
                }
            }
            DrainMessage::Completed(stream)
            | DrainMessage::StopRequested(stream)
            | DrainMessage::Panicked(stream) => {
                record_drain_terminal(
                    stream,
                    &mut stdout_terminal,
                    &mut stderr_terminal,
                    &mut lifecycle,
                );
                if message.requests_stop() {
                    stop.request(child, &mut lifecycle, "kill child");
                }
            }
        }
    };
    OwnedChildTerminal {
        reaped: completed_child,
        lifecycle,
        resolution,
    }
}

/// Applies one exact child observation to the pending cancellation state.
fn record_child_observation(
    observation: ChildObservation,
    child: &mut dyn ChildLifecycle,
    stop: &mut StopOnce,
    lifecycle: &mut Option<LifecycleFailure>,
    reaped: &mut Option<ReapedChild>,
    resolution: &mut ChildResolution,
    cancellation_pending: &mut bool,
) {
    match observation {
        ChildObservation::Reaped(observed) => {
            *reaped = Some(observed);
            *cancellation_pending = false;
        }
        ChildObservation::Running if *cancellation_pending => {
            *resolution = ChildResolution::Cancelled;
            *cancellation_pending = false;
            stop.request(child, lifecycle, "kill cancelled child");
        }
        ChildObservation::Running => {}
        ChildObservation::Interrupted => thread::sleep(WAIT_RETRY_BACKOFF),
    }
}

/// Observes natural completion or recovers one refused status observation.
fn observe_child(
    child: &mut dyn ObservedChildLifecycle,
    stop: &mut StopOnce,
    lifecycle: &mut Option<LifecycleFailure>,
) -> ChildObservation {
    match child.try_wait_child() {
        Ok(observation) => observation,
        Err(source) => match classify_wait_refusal(&source) {
            WaitRefusal::Interrupted => ChildObservation::Interrupted,
            WaitRefusal::Recover => {
                record_lifecycle(
                    lifecycle,
                    LifecycleFailure {
                        operation: "observe child completion",
                        detail: source.to_string(),
                    },
                );
                stop.request(child, lifecycle, "kill child after observation refusal");
                ChildObservation::Reaped(reap_child(child, stop))
            }
            WaitRefusal::FailStop => fail_stop_child(child),
        },
    }
}

/// Retains exactly one terminal notice for each drain worker.
fn record_drain_terminal(
    stream: DrainStream,
    stdout_terminal: &mut bool,
    stderr_terminal: &mut bool,
    lifecycle: &mut Option<LifecycleFailure>,
) {
    let terminal = match stream {
        DrainStream::Stdout => stdout_terminal,
        DrainStream::Stderr => stderr_terminal,
    };
    if *terminal {
        record_lifecycle(
            lifecycle,
            LifecycleFailure {
                operation: "receive output drain",
                detail: format!("the {stream:?} drain sent a duplicate terminal notice"),
            },
        );
    }
    *terminal = true;
}

/// Converts one stop result into a refusal, ignoring an already-dead
/// child exactly as [`Child::kill`] documents.
fn stop_failure(result: io::Result<()>, operation: &'static str) -> Option<LifecycleFailure> {
    match result {
        Ok(()) => None,
        Err(source) if source.kind() == io::ErrorKind::InvalidInput => None,
        Err(source) => Some(LifecycleFailure {
            operation,
            detail: source.to_string(),
        }),
    }
}

/// Classifies whether one refused wait can safely retry or must fail-stop.
fn classify_wait_refusal(source: &io::Error) -> WaitRefusal {
    if source.kind() == io::ErrorKind::Interrupted {
        return WaitRefusal::Interrupted;
    }
    #[cfg(unix)]
    if source.raw_os_error() == Some(Errno::CHILD.raw_os_error()) {
        return WaitRefusal::FailStop;
    }
    WaitRefusal::Recover
}

/// Reaps one child or retains it forever when exact status is unavailable.
fn reap_child(child: &mut dyn ChildLifecycle, stop: &mut StopOnce) -> ReapedChild {
    let mut recovery_failure = None;
    loop {
        match child.wait_child() {
            Ok(status) => {
                return ReapedChild {
                    status,
                    recovery_failure,
                };
            }
            Err(source) => match classify_wait_refusal(&source) {
                WaitRefusal::Interrupted => {}
                WaitRefusal::Recover => {
                    record_lifecycle(
                        &mut recovery_failure,
                        LifecycleFailure {
                            operation: "reap child",
                            detail: source.to_string(),
                        },
                    );
                    stop.request(
                        child,
                        &mut recovery_failure,
                        "kill child after wait refusal",
                    );
                    thread::sleep(WAIT_RETRY_BACKOFF);
                }
                WaitRefusal::FailStop => fail_stop_child(child),
            },
        }
    }
}

/// Retains an unrecoverable child authority without spinning or returning.
#[cfg(test)]
static CHILD_FAIL_STOP_ENTERED: AtomicBool = AtomicBool::new(false);

/// Retains an unrecoverable child authority without spinning or returning.
fn fail_stop_child(_child: &mut dyn ChildLifecycle) -> ! {
    #[cfg(test)]
    CHILD_FAIL_STOP_ENTERED.store(true, Ordering::Release);
    loop {
        thread::park();
    }
}

/// Converts one scoped drain join into a typed stream state.
fn join_result<Output, Failure>(
    result: thread::Result<Result<Output, Failure>>,
    operation: &'static str,
    stream: &'static str,
) -> Result<Result<Output, Failure>, LifecycleFailure> {
    result.map_err(|_panic| LifecycleFailure {
        operation,
        detail: format!("the {stream} drain panicked"),
    })
}

/// Records the first lifecycle refusal deterministically.
fn record_lifecycle(slot: &mut Option<LifecycleFailure>, failure: LifecycleFailure) {
    if slot.is_none() {
        *slot = Some(failure);
    }
}

/// Finishes one already-started child when a pipe invariant fails.
fn fail_started_child(
    child: &mut Child,
    operation: &'static str,
    detail: String,
) -> LifecycleFailure {
    let mut stopped = None;
    let mut stop = StopOnce::Available;
    stop.request(child, &mut stopped, "kill unpiped child");
    let reaped = reap_child(child, &mut stop);
    reaped
        .recovery_failure
        .or(stopped)
        .unwrap_or(LifecycleFailure { operation, detail })
}

/// Converts one generic joined child into its sole result or typed refusal.
fn finish_owned_child<Stdout, StdoutFailure, Output>(
    request: &ChildRequest,
    drained: DrainedChild<Stdout, StdoutFailure>,
    refuse_stdout: impl FnOnce(&ChildRequest, StdoutFailure) -> OrdinaryChildFailure,
    project: impl FnOnce(ExitStatus, Stdout, Capture) -> Output,
) -> Result<Output, OrdinaryChildFailure> {
    let DrainedChild {
        stdout,
        stderr,
        reaped,
        lifecycle,
    } = drained;
    let stdout_result = join_result(stdout, "join stdout drain", "standard-output")
        .map_err(|failure| ordinary_lifecycle_failure(request, failure))?;
    let stderr_result = join_result(stderr, "join stderr drain", "standard-error")
        .map_err(|failure| ordinary_lifecycle_failure(request, failure))?;
    let stdout_evidence = stdout_result.map_err(|failure| refuse_stdout(request, failure))?;
    let stderr_capture =
        stderr_result.map_err(|failure| ordinary_drain_failure(request, failure, false))?;
    if let Some(failure) = lifecycle {
        return Err(ordinary_lifecycle_failure(request, failure));
    }
    if let Some(failure) = reaped.recovery_failure {
        return Err(ordinary_lifecycle_failure(request, failure));
    }
    Ok(project(reaped.status, stdout_evidence, stderr_capture))
}

/// Finishes one ordinary captured-output child.
fn finish_captured_child(
    request: &ChildRequest,
    drained: DrainedChild,
) -> Result<ChildResult, OrdinaryChildFailure> {
    finish_owned_child(
        request,
        drained,
        |child_request, failure| ordinary_drain_failure(child_request, failure, true),
        |status, stdout, stderr| captured_child_result(request, status, stdout, stderr),
    )
}

/// Projects one fully joined artifact child through its fixed cause order.
fn finish_artifact_child(
    request: &ArtifactRequest,
    drained: DrainedChild<DrainedArtifact, RefusedArtifact>,
) -> Result<ArtifactResult, Error> {
    let DrainedChild {
        stdout,
        stderr,
        reaped,
        lifecycle,
    } = drained;
    let stream = artifact_join(stdout);
    let stderr_result = artifact_join(stderr);
    let (mut file, progress, stdout_cause) = match stream {
        Ok(DrainedArtifact { progress, file }) => (file, progress, None),
        Err(RefusedArtifact { failure, file }) => (file, failure.progress, Some(failure.cause)),
    };
    let ArtifactCapture {
        capture: stdout_capture,
        cause: stdout_capture_cause,
    } = capture_artifact(&mut file, progress.observed_bytes);
    let (stderr_capture, stderr_cause) = match stderr_result {
        Ok(capture) => (capture, None),
        Err(DrainFailure { detail, partial }) => (
            partial,
            Some(ArtifactCause::Io {
                operation: "read stderr",
                detail,
            }),
        ),
    };
    let child = ChildResult {
        completion: completion_of(reaped.status.code(), signal_of(reaped.status)),
        observation: captured_observation(request.child(), stdout_capture, stderr_capture),
    };
    let primary = stdout_cause
        .or(stdout_capture_cause)
        .or(stderr_cause)
        .or_else(|| lifecycle.map(artifact_lifecycle_cause))
        .or_else(|| reaped.recovery_failure.map(artifact_lifecycle_cause));
    if let Some(cause) = primary {
        return Err(artifact_execution_error(
            request,
            cause,
            child,
            progress.written_bytes,
        ));
    }
    Ok(ArtifactResult::new(
        child,
        CompleteArtifact::new(request.stdout().clone(), progress.written_bytes, file),
    ))
}

/// Propagates an artifact drain panic before any evidence is projected.
fn artifact_join<Output, Failure>(
    joined: thread::Result<Result<Output, Failure>>,
) -> Result<Output, Failure> {
    match joined {
        Ok(result) => result,
        Err(payload) => resume_unwind(payload),
    }
}

/// One bounded diagnostic capture plus its first descriptor refusal.
struct ArtifactCapture {
    /// The exact retained prefix and known child-observed total.
    capture: Capture,
    /// The first rewind, read, or final-rewind refusal.
    cause: Option<ArtifactCause>,
}

/// The retained artifact operations needed for diagnostic projection.
trait ArtifactReader: Read + Seek {}

impl<Reader: Read + Seek> ArtifactReader for Reader {}

/// Reads one bounded diagnostic prefix and restores the retained descriptor.
fn capture_artifact(file: &mut dyn ArtifactReader, observed_bytes: u64) -> ArtifactCapture {
    if let Err(source) = file.rewind() {
        return ArtifactCapture {
            capture: capture_bytes(&[], observed_bytes, MAX_CAPTURE_BYTES),
            cause: Some(ArtifactCause::Io {
                operation: "rewind artifact reader",
                detail: source.to_string(),
            }),
        };
    }
    let mut retained = Vec::with_capacity(MAX_CAPTURE_BYTES);
    let read_cause = (&mut *file)
        .take(u64::try_from(MAX_CAPTURE_BYTES).unwrap_or(u64::MAX))
        .read_to_end(&mut retained)
        .err()
        .map(|source| ArtifactCause::Io {
            operation: "read artifact diagnostic",
            detail: source.to_string(),
        });
    let rewind_cause = file.rewind().err().map(|source| ArtifactCause::Io {
        operation: "rewind artifact reader",
        detail: source.to_string(),
    });
    ArtifactCapture {
        capture: capture_bytes(&retained, observed_bytes, MAX_CAPTURE_BYTES),
        cause: read_cause.or(rewind_cause),
    }
}

/// Converts one lifecycle refusal into the artifact cause vocabulary.
fn artifact_lifecycle_cause(failure: LifecycleFailure) -> ArtifactCause {
    ArtifactCause::Io {
        operation: failure.operation,
        detail: failure.detail,
    }
}

/// Builds one post-spawn artifact refusal from joined child evidence.
fn artifact_execution_error(
    request: &ArtifactRequest,
    cause: ArtifactCause,
    child: ChildResult,
    total_bytes: u64,
) -> Error {
    Error::ArtifactExecution {
        failure: Box::new(ArtifactFailure::new(
            request.clone(),
            cause,
            child,
            PartialArtifact::new(request.stdout().clone(), total_bytes),
        )),
    }
}

/// Projects the ordinary bounded stream evidence into one child result.
fn captured_child_result(
    request: &ChildRequest,
    status: ExitStatus,
    stdout: Capture,
    stderr: Capture,
) -> ChildResult {
    ChildResult {
        completion: completion_of(status.code(), signal_of(status)),
        observation: captured_observation(request, stdout, stderr),
    }
}

/// Retains the exact command beside the bounded streams it produced.
fn captured_observation(request: &ChildRequest, stdout: Capture, stderr: Capture) -> Observation {
    Observation::captured(stdout, stderr).with_command(ExternalCommand::new(
        request.program.clone(),
        request.arguments.clone(),
    ))
}

/// Exercises the captured-output projection against explicit lifecycle states.
#[cfg(test)]
fn finish_child(request: &ChildRequest, drained: DrainedChild) -> Result<ChildResult, Error> {
    finish_captured_child(request, drained).map_err(OrdinaryChildFailure::into_error)
}

/// Converts one stream-specific refusal into the closed post-start carrier.
fn ordinary_drain_failure(
    request: &ChildRequest,
    failure: DrainFailure,
    stdout: bool,
) -> OrdinaryChildFailure {
    if stdout {
        OrdinaryChildFailure::ReadStdout {
            command: request.rendered(),
            detail: failure.detail,
        }
    } else {
        OrdinaryChildFailure::ReadStderr {
            command: request.rendered(),
            detail: failure.detail,
        }
    }
}

/// Converts one lifecycle refusal into the closed post-start carrier.
fn ordinary_lifecycle_failure(
    request: &ChildRequest,
    failure: LifecycleFailure,
) -> OrdinaryChildFailure {
    OrdinaryChildFailure::Lifecycle {
        command: request.rendered(),
        operation: failure.operation,
        detail: failure.detail,
    }
}

/// Converts one lifecycle refusal into the public child error.
fn lifecycle_error(request: &ChildRequest, failure: LifecycleFailure) -> Error {
    Error::Lifecycle {
        command: request.rendered(),
        operation: failure.operation,
        detail: failure.detail,
    }
}

/// Drains one child stream with a fixed read buffer and bounded
/// retained prefix.
fn drain_capture(reader: &mut dyn Read) -> Result<Capture, DrainFailure> {
    drain_capture_from(reader, Vec::with_capacity(MAX_CAPTURE_BYTES), 0)
}

/// Drains an artifact diagnostic stream through EOF after its first refusal.
fn drain_artifact_capture(
    reader: &mut dyn Read,
    notifier: &mut DrainNotifier,
) -> Result<Capture, DrainFailure> {
    drain_artifact_capture_from(reader, notifier, Vec::with_capacity(MAX_CAPTURE_BYTES), 0)
}

/// Continues an artifact diagnostic drain from one explicit exact state.
fn drain_artifact_capture_from(
    reader: &mut dyn Read,
    notifier: &mut DrainNotifier,
    mut retained: Vec<u8>,
    mut total_bytes: u64,
) -> Result<Capture, DrainFailure> {
    let mut first_detail = None;
    let mut buffer = [0; 16 * 1024];
    loop {
        let length = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(length) if length <= buffer.len() => length,
            Ok(_length) => {
                record_artifact_drain_refusal(
                    &mut first_detail,
                    notifier,
                    "the reader returned more bytes than its buffer holds".to_owned(),
                );
                retry_stream_tail();
                continue;
            }
            Err(source) if source.kind() == io::ErrorKind::Interrupted => continue,
            Err(source) => {
                record_artifact_drain_refusal(&mut first_detail, notifier, source.to_string());
                retry_stream_tail();
                continue;
            }
        };
        let bytes = u64::from(u16::try_from(length).unwrap_or(u16::MAX));
        let Some(next_total) = total_bytes.checked_add(bytes) else {
            record_artifact_drain_refusal(
                &mut first_detail,
                notifier,
                "the stream byte count exceeded u64::MAX".to_owned(),
            );
            fail_stop_stream();
        };
        total_bytes = next_total;
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "retained is extended by at most this remaining bounded capacity"
        )]
        let available = MAX_CAPTURE_BYTES - retained.len();
        let keep = available.min(length);
        let (chunk, _unused) = buffer.split_at(keep);
        retained.extend_from_slice(chunk);
    }
    let capture = capture_bytes(&retained, total_bytes, MAX_CAPTURE_BYTES);
    match first_detail {
        Some(detail) => Err(DrainFailure {
            detail,
            partial: capture,
        }),
        None => Ok(capture),
    }
}

/// Records only the first artifact diagnostic refusal and requests stop once.
fn record_artifact_drain_refusal(
    first_detail: &mut Option<String>,
    notifier: &mut DrainNotifier,
    detail: String,
) {
    if first_detail.is_none() {
        *first_detail = Some(detail);
        notifier.stop_requested();
    }
}

/// Drains one stream while retaining at most the explicit bound.
fn drain_capture_with_limit(reader: &mut dyn Read, limit: usize) -> Result<Capture, DrainFailure> {
    drain_capture_with_limit_from(
        reader,
        Vec::with_capacity(limit.min(MAX_CAPTURE_BYTES)),
        0,
        limit,
    )
}

/// Continues a bounded drain from one explicit state so every refusal
/// can be proved without requiring an impossibly large real stream.
fn drain_capture_from(
    reader: &mut dyn Read,
    retained: Vec<u8>,
    total_bytes: u64,
) -> Result<Capture, DrainFailure> {
    drain_capture_with_limit_from(reader, retained, total_bytes, MAX_CAPTURE_BYTES)
}

/// Continues a bounded drain under one explicit retention limit.
fn drain_capture_with_limit_from(
    reader: &mut dyn Read,
    mut retained: Vec<u8>,
    mut total_bytes: u64,
    limit: usize,
) -> Result<Capture, DrainFailure> {
    let mut buffer = [0; 16 * 1024];
    loop {
        let length = reader.read(&mut buffer).map_err(|source| {
            capture_drain_failure(source.to_string(), &retained, total_bytes, limit)
        })?;
        if length == 0 {
            break;
        }
        let bytes = u64::try_from(length).unwrap_or(u64::MAX);
        total_bytes = total_bytes.checked_add(bytes).ok_or_else(|| {
            capture_drain_failure(
                "the stream byte count exceeded u64::MAX".to_owned(),
                &retained,
                total_bytes,
                limit,
            )
        })?;
        let available = limit.checked_sub(retained.len()).ok_or_else(|| {
            capture_drain_failure(
                "the retained prefix exceeded its configured bound".to_owned(),
                &retained,
                total_bytes,
                limit,
            )
        })?;
        let keep = available.min(length);
        let chunk = buffer.get(..keep).ok_or_else(|| {
            capture_drain_failure(
                "the reader returned more bytes than its buffer holds".to_owned(),
                &retained,
                total_bytes,
                limit,
            )
        })?;
        retained.extend_from_slice(chunk);
    }
    Ok(capture_bytes(&retained, total_bytes, limit))
}

/// Retains every representable bounded byte known before a drain refusal.
fn capture_drain_failure(
    detail: String,
    retained: &[u8],
    total_bytes: u64,
    limit: usize,
) -> DrainFailure {
    let retained_end = retained.len().min(limit);
    let bounded_retained = retained.get(..retained_end).unwrap_or_default();
    DrainFailure {
        detail,
        partial: capture_bytes(bounded_retained, total_bytes, limit),
    }
}

/// Converts one bounded byte prefix into the model's UTF-8 capture.
#[expect(
    clippy::expect_used,
    reason = "the retained text is trimmed to both the byte limit and exact stream total"
)]
fn capture_bytes(bytes: &[u8], total_bytes: u64, limit: usize) -> Capture {
    let text = String::from_utf8_lossy(bytes);
    let total_limit = usize::try_from(total_bytes).unwrap_or(usize::MAX);
    let retained_limit = limit.min(total_limit);
    let retained = if text.len() <= retained_limit {
        text.as_ref()
    } else {
        let end = text
            .char_indices()
            .map(|(offset, _character)| offset)
            .take_while(|offset| *offset <= retained_limit)
            .last()
            .unwrap_or_default();
        text.get(..end).unwrap_or_default()
    };
    let capture = if limit == MAX_CAPTURE_BYTES {
        Capture::new(retained, total_bytes)
    } else {
        Capture::structured(retained, total_bytes)
    };
    capture.expect("the bounded prefix must satisfy Capture")
}

/// The completion one exit code and signal number describe.
fn completion_of(code: Option<i32>, signal: Option<i32>) -> Completion {
    if let Some(number) = signal
        && let Some(value) = u8::try_from(number).ok().and_then(NonZeroU8::new)
    {
        return Completion::Failed {
            exit: FailedExit::Signal { signal: value },
        };
    }
    let Some(number) = code else {
        return Completion::Failed {
            exit: FailedExit::Code {
                code: NonZeroU8::MAX,
            },
        };
    };
    let Some(value) = u8::try_from(number).ok().and_then(NonZeroU8::new) else {
        if number == SUCCESS_CODE {
            return Completion::Succeeded;
        }
        return Completion::Failed {
            exit: FailedExit::Code {
                code: NonZeroU8::MAX,
            },
        };
    };
    Completion::Failed {
        exit: FailedExit::Code { code: value },
    }
}

/// The signal one exit status carries, on platforms that report one.
#[cfg(unix)]
fn signal_of(status: ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt as _;
    status.signal()
}

/// The signal one exit status carries; no non-Unix platform reports
/// one.
#[cfg(not(unix))]
const fn signal_of(_status: ExitStatus) -> Option<i32> {
    None
}

/// The path one directory names, for adapters composing requests.
#[inline]
#[must_use]
pub fn owned_directory(root: &Path, name: &str) -> PathBuf {
    root.join(name)
}

#[cfg(test)]
/// Child-boundary tests: the scrubbed environment, the bounded
/// capture, and the completion each exit produces, grouped by contract
/// function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
#[expect(
    clippy::panic,
    reason = "let-else destructuring in tests refuses with a panic by design"
)]
mod tests {
    use super::ChildRequest;
    use std::env;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn child_scrub_closes_every_build_and_repository_redirector() {
        assert_eq!(
            super::REMOVED_VARIABLES,
            [
                "CARGO_LLVM_COV",
                "CARGO_LLVM_COV_BUILD_DIR",
                "CARGO_LLVM_COV_SHOW_ENV",
                "CARGO_LLVM_COV_TARGET_DIR",
                "CARGO_TARGET_DIR",
                "CARGO_BUILD_TARGET_DIR",
                "CARGO_BUILD_BUILD_DIR",
                "CARGO_RESOLVER_LOCKFILE_PATH",
                "GIT_DIR",
                "GIT_INDEX_FILE",
                "GIT_WORK_TREE",
                "LLVM_PROFILE_FILE",
                "RUSTC_WRAPPER",
                "RUSTC_WORKSPACE_WRAPPER",
                "__CARGO_LLVM_COV_RUSTC_WRAPPER",
                "__CARGO_LLVM_COV_RUSTC_WRAPPER_CRATE_NAMES",
                "__CARGO_LLVM_COV_RUSTC_WRAPPER_RUSTFLAGS",
            ]
        );
    }

    mod cargo_environment {
        use super::super::cargo_environment;
        use std::path::Path;

        #[cfg(unix)]
        use core::error::Error;

        #[cfg(unix)]
        #[test]
        #[expect(
            clippy::panic_in_result_fn,
            reason = "exact isolation assertions follow fallible native process arrangement"
        )]
        fn confines_concurrent_builds_despite_an_ambient_intermediate_environment()
        -> Result<(), Box<dyn Error>> {
            use fixture_harness::workspace::{REMOVED_VARIABLES, STABLE_TOOLCHAIN};
            use serde_json::Value;
            use std::fs;
            use std::io;
            use std::process::Command;
            use std::thread;

            let owned = tempfile::tempdir()?;
            let root = fs::canonicalize(owned.path())?;
            let workspace = root.join("workspace");
            let shared = root.join("ambient-intermediates");
            fs::create_dir_all(workspace.join("src"))?;
            fs::create_dir_all(&shared)?;
            fs::write(shared.join("sentinel"), b"unchanged")?;
            fs::write(
                workspace.join("Cargo.toml"),
                "[package]\nname='private-build-dir-witness'\nversion='0.0.0'\nedition='2024'\n",
            )?;
            fs::write(workspace.join("src/lib.rs"), "pub fn value() -> u8 { 7 }\n")?;
            fs::write(
                root.join("Cargo.lock"),
                "version = 4\n[[package]]\nname = 'private-build-dir-witness'\nversion = '0.0.0'\n",
            )?;
            let lockfile = root.join("Cargo.lock");

            let targets = [root.join("unit/target"), root.join("property/target")];
            let commands = targets.each_ref().map(|target| {
                let mut command = Command::new("cargo");
                for variable in REMOVED_VARIABLES {
                    command.env_remove(variable);
                }
                command
                    .args(["build", "--lib", "--locked", "--offline"])
                    .args(["--message-format=json", "--target-dir"])
                    .arg(target)
                    .current_dir(&workspace)
                    .env("RUSTUP_TOOLCHAIN", STABLE_TOOLCHAIN);
                command.env("CARGO_BUILD_BUILD_DIR", &shared);
                command.envs(cargo_environment(target, &lockfile));
                command
            });

            let outputs = thread::scope(|scope| {
                let workers = commands.map(|mut command| scope.spawn(move || command.output()));
                workers.map(|worker| {
                    worker.join().map_err(|cause| {
                        io::Error::other(format!("native worker panicked: {cause:?}"))
                    })?
                })
            });

            let inspected = targets
                .iter()
                .zip(outputs)
                .map(|(target, completion)| {
                    let output = completion?;
                    let diagnostic = String::from_utf8(output.stderr)?;
                    let events = String::from_utf8(output.stdout)?
                        .lines()
                        .map(serde_json::from_str::<Value>)
                        .collect::<Result<Vec<_>, _>>()?;
                    let artifacts = events
                        .iter()
                        .filter(|event| {
                            event.get("reason").and_then(Value::as_str) == Some("compiler-artifact")
                        })
                        .collect::<Vec<_>>();
                    let [artifact]: [&Value; 1] = artifacts.try_into().map_err(|unexpected| {
                        io::Error::other(format!(
                            "expected exactly one native artifact, observed {unexpected:?}; Cargo diagnostic: {diagnostic}"
                        ))
                    })?;
                    let fresh = artifact
                        .get("fresh")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| io::Error::other("artifact freshness is required"))?;
                    let paths = artifact
                        .get("filenames")
                        .and_then(Value::as_array)
                        .ok_or_else(|| io::Error::other("artifact paths are required"))?
                        .iter()
                        .map(|value| {
                            let filename = value
                                .as_str()
                                .ok_or_else(|| io::Error::other("artifact path must be text"))?;
                            Ok::<bool, io::Error>(Path::new(filename).starts_with(target))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok::<_, Box<dyn Error>>(((output.status.code(), fresh, paths), diagnostic))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let (actual, diagnostics): (Vec<_>, Vec<_>) = inspected.into_iter().unzip();
            let success: i32 = 0;
            assert_eq!(
                actual,
                vec![
                    (Some(success), false, vec![true, true]),
                    (Some(success), false, vec![true, true])
                ],
                "Cargo diagnostics: {diagnostics:?}"
            );
            assert_eq!(fs::read_dir(&shared)?.count(), 1);
            assert_eq!(fs::read(shared.join("sentinel"))?, b"unchanged");
            Ok(())
        }

        #[cfg(unix)]
        #[test]
        #[expect(
            clippy::panic_in_result_fn,
            reason = "exact isolation assertions follow fallible native process arrangement"
        )]
        fn confines_concurrent_builds_despite_an_ambient_intermediate_configuration()
        -> Result<(), Box<dyn Error>> {
            use alloc::collections::BTreeMap;
            use fixture_harness::workspace::{REMOVED_VARIABLES, STABLE_TOOLCHAIN};
            use serde_json::Value;
            use std::{fs, io, process::Command, thread};

            let owned = tempfile::tempdir()?;
            let root = fs::canonicalize(owned.path())?;
            let workspace = root.join("workspace");
            let shared = root.join("ambient-intermediates");
            fs::create_dir_all(workspace.join("src"))?;
            fs::create_dir_all(&shared)?;
            fs::write(shared.join("sentinel"), b"unchanged")?;
            let manifest =
                "[package]\nname='private-build-dir-witness'\nversion='0.0.0'\nedition='2024'\n";
            fs::write(workspace.join("Cargo.toml"), manifest)?;
            fs::write(workspace.join("src/lib.rs"), "pub fn value() -> u8 { 7 }\n")?;
            let resolution =
                "version = 4\n[[package]]\nname = 'private-build-dir-witness'\nversion = '0.0.0'\n";
            fs::write(root.join("Cargo.lock"), resolution)?;
            fs::create_dir_all(workspace.join(".cargo"))?;
            let configuration =
                BTreeMap::from([("build", BTreeMap::from([("build-dir", &shared)]))]);
            let configuration_file = workspace.join(".cargo/config.toml");
            fs::write(configuration_file, toml::to_string(&configuration)?)?;
            let targets = [root.join("unit/target"), root.join("property/target")];
            let commands = targets.each_ref().map(|target| {
                let mut command = Command::new("cargo");
                for variable in REMOVED_VARIABLES {
                    command.env_remove(variable);
                }
                command
                    .args(["build", "--lib", "--locked", "--offline"])
                    .args(["--message-format=json", "--target-dir"])
                    .arg(target)
                    .current_dir(&workspace)
                    .env("RUSTUP_TOOLCHAIN", STABLE_TOOLCHAIN);

                command.envs(cargo_environment(target, &root.join("Cargo.lock")));
                command
            });

            let outputs = thread::scope(|scope| {
                let workers = commands.map(|mut command| scope.spawn(move || command.output()));
                workers.map(|worker| {
                    worker.join().map_err(|cause| {
                        io::Error::other(format!("native worker panicked: {cause:?}"))
                    })?
                })
            });

            let inspected = targets
                .iter()
                .zip(outputs)
                .map(|(target, completion)| {
                    let output = completion?;
                    let diagnostic = String::from_utf8(output.stderr)?;
                    let events = String::from_utf8(output.stdout)?
                        .lines()
                        .map(serde_json::from_str::<Value>)
                        .collect::<Result<Vec<_>, _>>()?;
                    let artifacts = events
                        .iter()
                        .filter(|event| {
                            event.get("reason").and_then(Value::as_str) == Some("compiler-artifact")
                        })
                        .collect::<Vec<_>>();
                    let [artifact]: [&Value; 1] = artifacts.try_into().map_err(|unexpected| {
                        io::Error::other(format!(
                            "expected exactly one native artifact, observed {unexpected:?}; Cargo diagnostic: {diagnostic}"
                        ))
                    })?;
                    let fresh = artifact
                        .get("fresh")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| io::Error::other("artifact freshness is required"))?;
                    let paths = artifact
                        .get("filenames")
                        .and_then(Value::as_array)
                        .ok_or_else(|| io::Error::other("artifact paths are required"))?
                        .iter()
                        .map(|value| {
                            let filename = value
                                .as_str()
                                .ok_or_else(|| io::Error::other("artifact path must be text"))?;
                            Ok::<bool, io::Error>(Path::new(filename).starts_with(target))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok::<_, Box<dyn Error>>(((output.status.code(), fresh, paths), diagnostic))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let (actual, diagnostics): (Vec<_>, Vec<_>) = inspected.into_iter().unzip();
            let success: i32 = 0;
            assert_eq!(
                actual,
                vec![
                    (Some(success), false, vec![true, true]),
                    (Some(success), false, vec![true, true])
                ],
                "Cargo diagnostics: {diagnostics:?}"
            );
            assert_eq!(fs::read_dir(&shared)?.count(), 1);
            assert_eq!(fs::read(shared.join("sentinel"))?, b"unchanged");
            Ok(())
        }

        #[test]
        fn separates_private_builds_and_shared_lock_paths() {
            let environment = cargo_environment(
                Path::new("/owned/task/target"),
                Path::new("/owned/cargo/Cargo.lock"),
            );

            assert_eq!(
                environment,
                vec![
                    (
                        "CARGO_TARGET_DIR".to_owned(),
                        "/owned/task/target".to_owned(),
                    ),
                    (
                        "CARGO_BUILD_BUILD_DIR".to_owned(),
                        "/owned/task/target".to_owned(),
                    ),
                    (
                        "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
                        "/owned/cargo/Cargo.lock".to_owned(),
                    ),
                ]
            );
        }
    }

    /// Builds one path through the real root authority for contract-only tests.
    #[cfg(unix)]
    fn owned_path(relative: &str) -> (tempfile::TempDir, super::OwnedArtifactPath) {
        let directory = tempfile::tempdir().expect("the owned root must exist");
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
            .expect("the owned root must be owner-only");
        let path = super::AbsolutePath::parse(
            directory
                .path()
                .to_str()
                .expect("the owned root path must be UTF-8"),
        )
        .expect("the owned root must be absolute");
        let root =
            super::OwnedArtifactRoot::open(path).expect("the owned root descriptor must open");
        let relative_path =
            super::RepositoryPath::parse(relative).expect("the artifact path must be canonical");
        (directory, root.bind(relative_path))
    }

    /// One request running the given shell-free program.
    fn request(program: &str, arguments: &[&str]) -> ChildRequest {
        ChildRequest {
            program: program.to_owned(),
            arguments: arguments.iter().map(|part| (*part).to_owned()).collect(),
            directory: env::temp_dir(),
            environment: Vec::new(),
            stdout_capture: super::StdoutCapture::Diagnostic,
        }
    }

    #[cfg(unix)]
    mod owned_root_identity {
        use crate::model::repository::AbsolutePath;
        use crate::process::{
            ArtifactCause, OwnedRootIdentity, OwnedRootRetentionError, observed_root_stat,
            revalidate_root_stat, root_inspection_cause, root_retention_inspection,
        };
        use rustix::fs::fstat;
        use rustix::io::Errno;
        use std::fs::{self, File};
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::Path;

        fn absolute(path: &Path) -> AbsolutePath {
            AbsolutePath::parse(path.to_str().expect("the root path must be UTF-8"))
                .expect("the root must be absolute")
        }

        fn captured_root() -> (tempfile::TempDir, OwnedRootIdentity) {
            let directory = tempfile::tempdir().expect("the root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the root must be owner-only");
            let identity = OwnedRootIdentity::capture(absolute(directory.path()))
                .expect("the root identity must be captured");
            (directory, identity)
        }

        mod capture {
            use super::*;
            use std::os::unix::fs::symlink;

            #[test]
            fn refuses_a_missing_root() {
                let parent = tempfile::tempdir().expect("the fixture parent must exist");
                let missing = parent.path().join("missing");

                let capture = OwnedRootIdentity::capture(absolute(&missing))
                    .expect_err("a missing root cannot yield identity authority");

                assert!(matches!(capture, ArtifactCause::Io { .. }));
            }

            #[test]
            fn captures_an_owner_only_directory() {
                let directory = tempfile::tempdir().expect("the root must exist");
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the root must be owner-only");
                let expected = absolute(directory.path());

                let identity = OwnedRootIdentity::capture(expected.clone())
                    .expect("the root identity must be captured");

                assert_eq!(identity.path(), &expected);
            }

            #[test]
            fn refuses_a_nondirectory_root() {
                let parent = tempfile::tempdir().expect("the fixture parent must exist");
                let file = parent.path().join("file");
                fs::File::create(&file).expect("the file root must exist");

                let error = OwnedRootIdentity::capture(absolute(&file))
                    .expect_err("a file cannot yield identity authority");

                assert!(matches!(error, ArtifactCause::NotDirectory { .. }));
            }

            #[test]
            fn refuses_a_symbolic_link_root() {
                let parent = tempfile::tempdir().expect("the fixture parent must exist");
                let link = parent.path().join("link");
                symlink(parent.path(), &link).expect("the symbolic-link root must exist");
                let expected = link.clone();

                let error = OwnedRootIdentity::capture(absolute(&link))
                    .expect_err("a symbolic link cannot yield identity authority");

                assert_eq!(error, ArtifactCause::Symlink { path: expected });
            }

            #[test]
            fn refuses_a_wide_root() {
                let parent = tempfile::tempdir().expect("the fixture parent must exist");
                let wide = parent.path().join("wide");
                fs::create_dir_all(&wide).expect("the wide root must exist");
                fs::set_permissions(&wide, fs::Permissions::from_mode(0o755))
                    .expect("the wide root mode must be set");

                let error = OwnedRootIdentity::capture(absolute(&wide))
                    .expect_err("a wide root cannot yield identity authority");

                assert!(matches!(error, ArtifactCause::WrongMode { .. }));
            }
        }

        mod create_artifact_executor {
            use crate::model::repository::AbsolutePath;
            use crate::process::{ArtifactCause, OwnedRootIdentity};
            use core::sync::atomic::Ordering;
            use std::fs;
            use std::os::unix::fs::PermissionsExt as _;
            use std::path::PathBuf;

            fn capability() -> (tempfile::TempDir, OwnedRootIdentity) {
                let directory = tempfile::tempdir().expect("the invocation root must exist");
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the invocation root must be owner-only");
                let path = AbsolutePath::parse(
                    directory
                        .path()
                        .to_str()
                        .expect("the invocation root path must be UTF-8"),
                )
                .expect("the invocation root must be absolute");
                let capability = OwnedRootIdentity::capture(path)
                    .expect("the invocation root capability must open");
                (directory, capability)
            }

            #[test]
            fn creates_one_owner_only_child_root() {
                let (directory, capability) = capability();

                let executor = capability
                    .create_artifact_executor()
                    .expect("the configured child root must open");

                let child = PathBuf::from(executor.root.path.to_string());
                assert!(child.starts_with(directory.path()));
                assert_eq!(
                    fs::metadata(child)
                        .expect("the configured child root must inspect")
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700
                );
            }

            #[test]
            fn refuses_a_drifted_root_mode() {
                let (directory, capability) = capability();
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                    .expect("the invocation root mode must drift");

                let error = capability
                    .create_artifact_executor()
                    .expect_err("the drifted invocation root must refuse");

                assert!(matches!(error, ArtifactCause::WrongMode { .. }));
            }

            #[test]
            fn refuses_a_missing_lexical_root() {
                let (directory, capability) = capability();
                let removed = directory.path().with_extension("removed");
                fs::rename(directory.path(), &removed)
                    .expect("the lexical invocation root must move");

                let error = capability
                    .create_artifact_executor()
                    .expect_err("the missing lexical invocation root must refuse");
                fs::rename(&removed, directory.path())
                    .expect("the lexical invocation root must restore for cleanup");

                assert!(matches!(error, ArtifactCause::Io { .. }));
            }

            #[test]
            fn refuses_an_exhausted_child_sequence() {
                let (_directory, capability) = capability();
                capability.next_child.store(u64::MAX, Ordering::Release);

                let error = capability
                    .create_artifact_executor()
                    .expect_err("the exhausted child sequence must refuse");

                assert!(matches!(error, ArtifactCause::Io { .. }));
            }

            #[test]
            fn classifies_every_created_root_setup_refusal() {
                super::super::artifact_creation::assert_created_root_setup_refusals(0);
                super::super::artifact_creation::assert_configured_child_transition_refusals();
            }
        }

        #[test]
        fn classifies_root_inspection_refusal() {
            let inspection = root_inspection_cause(Errno::BADF);

            assert!(matches!(inspection, ArtifactCause::Io { .. }));
        }

        #[test]
        fn classifies_root_retention_inspection_refusal() {
            let retention = root_retention_inspection(Errno::BADF);

            assert!(matches!(
                retention,
                OwnedRootRetentionError::Inspection { .. }
            ));
        }

        #[test]
        fn classifies_every_root_stat_invariant() {
            let (directory, identity) = captured_root();
            let actual = fstat(&identity.directory).expect("the pinned root must be inspectable");
            assert_eq!(revalidate_root_stat(&identity, &actual), Ok(()));

            let file_path = directory.path().join("regular");
            let file = File::create(file_path).expect("the regular-file fixture must exist");
            let regular = fstat(&file).expect("the regular file must be inspectable");
            assert!(matches!(
                revalidate_root_stat(&identity, &regular),
                Err(OwnedRootRetentionError::WrongType {
                    actual: "regular file"
                })
            ));

            let mut wrong_owner = actual;
            wrong_owner.st_uid = wrong_owner.st_uid.wrapping_add(1);
            assert!(matches!(
                revalidate_root_stat(&identity, &wrong_owner),
                Err(OwnedRootRetentionError::WrongOwner { .. })
            ));

            let mut wrong_mode = actual;
            wrong_mode.st_mode ^= 0o100;
            assert!(matches!(
                revalidate_root_stat(&identity, &wrong_mode),
                Err(OwnedRootRetentionError::WrongMode { .. })
            ));
        }

        #[test]
        fn classifies_lexical_inspection_and_replacement() {
            let (_directory, identity) = captured_root();
            let actual = fstat(&identity.directory).expect("the pinned root must be inspectable");

            observed_root_stat(Ok(actual)).expect("a captured stat must remain accepted");
            assert!(matches!(
                observed_root_stat(Err(Errno::NOENT)),
                Err(OwnedRootRetentionError::Missing)
            ));
            assert!(matches!(
                observed_root_stat(Err(Errno::BADF)),
                Err(OwnedRootRetentionError::Inspection { .. })
            ));
            assert_eq!(identity.revalidate(), Ok(()));

            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let root = parent.path().join("root");
            let replacement = parent.path().join("replacement");
            fs::create_dir_all(&root).expect("the original root must exist");
            fs::create_dir_all(&replacement).expect("the replacement root must exist");
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
                .expect("the original root must be owner-only");
            fs::set_permissions(&replacement, fs::Permissions::from_mode(0o700))
                .expect("the replacement root must be owner-only");
            let replacement_identity = OwnedRootIdentity::capture(absolute(&root))
                .expect("the original identity must be captured");
            fs::remove_dir(&root).expect("the original lexical root must be removed");
            fs::rename(&replacement, &root).expect("the distinct root must replace it");

            assert_eq!(
                replacement_identity.revalidate(),
                Err(OwnedRootRetentionError::Replaced)
            );
        }
    }

    #[cfg(not(unix))]
    mod owned_root_identity {
        mod capture {
            use crate::model::repository::AbsolutePath;
            use crate::process::OwnedRootIdentity;

            #[test]
            fn retains_the_exact_portable_marker_path() {
                let expected = AbsolutePath::parse("/owned/root")
                    .expect("the portable root path must be absolute");

                let identity = OwnedRootIdentity::capture(expected.clone())
                    .expect("the portable root marker must be captured");

                assert_eq!(identity.path(), &expected);
            }
        }
    }

    mod boundary_contract {
        use crate::process::{Completion, completion_of, owned_directory};
        use std::path::Path;

        #[test]
        fn classifies_each_unreported_or_invalid_exit_shape() {
            let invalid: i32 = -1;
            assert!(matches!(
                completion_of(None, None),
                Completion::Failed { .. }
            ));
            assert!(matches!(
                completion_of(Some(invalid), None),
                Completion::Failed { .. }
            ));
        }

        #[test]
        fn derives_an_owned_child_directory() {
            assert_eq!(
                owned_directory(Path::new("/tmp/root"), "task-a"),
                Path::new("/tmp/root/task-a")
            );
        }
    }

    #[cfg(unix)]
    mod artifact_mode_value {
        use crate::process::artifact_mode_value;
        use rustix::fs::RawMode;

        #[test]
        fn preserves_owner_only_permissions() {
            let mode: RawMode = 0o700;

            let stable = artifact_mode_value(mode);

            assert_eq!(stable, 0o700);
        }
    }

    #[cfg(unix)]
    pub(in crate::process) mod artifact_creation {
        use super::request;
        use crate::model::repository::{AbsolutePath, MAX_PATH_BYTES, RepositoryPath};
        use crate::process::{
            ARTIFACT_DIRECTORY_MODE, ArtifactCause, ArtifactComponent, ArtifactIdentity,
            ArtifactParentOpening, ArtifactRollbackRefusal, CONFIGURED_ARTIFACT_LIMIT_BYTES,
            CONFIGURED_ARTIFACT_ROOT_PREFIX, CreatedArtifactEntry, OWNED_DIRECTORY_OPEN_FLAGS,
            OwnedArtifactRoot, OwnedRootIdentity, ParentCapability, PreparedArtifactParent,
            ProcessArtifactExecutor, artifact_identity, artifact_kind, component_open_cause,
            configured_artifact_path, push_rollback_refusal, root_open_cause, verify_cloexec,
            verify_cloexec_with_inspection, verify_directory, verify_directory_capability,
            verify_directory_capability_with_inspection, verify_leaf, verify_link_count,
            verify_owner,
        };
        use alloc::sync::Arc;
        use core::num::NonZeroU64;
        use core::panic::AssertUnwindSafe;
        use core::sync::atomic::Ordering;
        use rustix::fs::{
            AtFlags, CWD, FileType, Mode, OFlags, fchmod, fstat, mkdirat, open, statat,
        };
        use rustix::io::{Errno, FdFlags, fcntl_getfd, fcntl_setfd};
        use std::fs;
        use std::io::{Error as IoError, Seek as _, SeekFrom, Write as _, read_to_string};
        use std::os::fd::AsFd as _;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
        use std::panic::catch_unwind;
        use std::path::{Path, PathBuf};
        use std::sync::Barrier;
        use std::thread;

        fn root() -> (tempfile::TempDir, OwnedArtifactRoot) {
            let directory = tempfile::tempdir().expect("the owned root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root must be owner-only");
            let path = absolute(directory.path());
            let root = OwnedArtifactRoot::open(path).expect("the owned root descriptor must open");
            (directory, root)
        }

        fn absolute(path: &Path) -> AbsolutePath {
            AbsolutePath::parse(path.to_str().expect("the owned root path must be UTF-8"))
                .expect("the owned root must be absolute")
        }

        #[test]
        fn owned_directory_open_flags_require_every_capability() {
            assert_eq!(
                OWNED_DIRECTORY_OPEN_FLAGS,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
            );
        }

        fn target(root: &OwnedArtifactRoot, path: &str) -> super::super::OwnedArtifactPath {
            root.bind(RepositoryPath::parse(path).expect("the artifact path must be canonical"))
        }

        fn different(identity: ArtifactIdentity) -> ArtifactIdentity {
            ArtifactIdentity {
                inode: identity.inode.wrapping_add(1),
                ..identity
            }
        }

        fn prepared_at<'root>(
            root: &'root OwnedArtifactRoot,
            artifact: &'root super::super::OwnedArtifactPath,
            segment: &str,
        ) -> PreparedArtifactParent<'root> {
            let mut prepared = PreparedArtifactParent::new(
                root,
                artifact,
                root.setup
                    .lock()
                    .expect("the setup lock must remain healthy"),
            );
            prepared.relative_parent.push(segment);
            prepared.display_parent.push(segment);
            prepared
        }

        fn created_opening<'root>(
            root: &'root OwnedArtifactRoot,
            artifact: &'root super::super::OwnedArtifactPath,
            segment: &str,
        ) -> (PreparedArtifactParent<'root>, ArtifactParentOpening) {
            let mut prepared = prepared_at(root, artifact, segment);
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let opening = prepared
                .create_missing_parent(segment, flags, &mut |_| {})
                .expect("the created parent must open before verification");
            (prepared, opening)
        }

        fn invocation_capability() -> (tempfile::TempDir, OwnedRootIdentity) {
            let directory = tempfile::tempdir().expect("the invocation root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the invocation root must be owner-only");
            let capability = OwnedRootIdentity::capture(absolute(directory.path()))
                .expect("the invocation root capability must open");
            (directory, capability)
        }

        fn long_absolute() -> AbsolutePath {
            let mut components = vec!["a".repeat(254); 16];
            components.push("a".to_owned());
            let text = format!("/{}", components.join("/"));
            assert!(text.len() <= MAX_PATH_BYTES);
            AbsolutePath::parse(&text).expect("the long parent must remain valid")
        }

        #[derive(Clone, Copy)]
        enum CreatedRootScenario {
            Flags,
            InspectBefore,
            IdentityBefore,
            KindBefore,
            Restrict,
            InspectAfter,
            ModeAfter,
            IdentityAfter,
        }

        #[expect(
            clippy::unwrap_in_result,
            reason = "the test fixture must panic rather than disguise setup failure as product behavior"
        )]
        fn created_root_result(
            scenario: CreatedRootScenario,
        ) -> Result<OwnedArtifactRoot, ArtifactCause> {
            let directory = tempfile::tempdir().expect("the created-root fixture must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the created-root fixture must be owner-only");
            let path = absolute(directory.path());
            let display = PathBuf::from(path.to_string());
            let descriptor = open(
                &display,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .expect("the created-root descriptor must open");
            let stat = fstat(&descriptor).expect("the created-root identity must remain readable");
            let regular = fs::File::create(directory.path().join("regular"))
                .expect("the regular-file stat fixture must exist");
            let regular_stat =
                fstat(&regular).expect("the regular-file identity must remain readable");
            let mut flags = Ok(());
            let mut before = Ok(stat);
            let mut restrict = Ok(());
            let mut after = Ok(stat);
            let mut expected = artifact_identity(&stat);
            match scenario {
                CreatedRootScenario::Flags => {
                    flags = Err(ArtifactCause::MissingCloseOnExec { path: display });
                }
                CreatedRootScenario::InspectBefore => before = Err(Errno::BADF),
                CreatedRootScenario::IdentityBefore => expected = different(expected),
                CreatedRootScenario::KindBefore => {
                    before = Ok(regular_stat);
                    expected = artifact_identity(&regular_stat);
                }
                CreatedRootScenario::Restrict => restrict = Err(Errno::BADF),
                CreatedRootScenario::InspectAfter => after = Err(Errno::BADF),
                CreatedRootScenario::ModeAfter => {
                    let mut wrong_mode = stat;
                    wrong_mode.st_mode ^= 0o100;
                    after = Ok(wrong_mode);
                }
                CreatedRootScenario::IdentityAfter => {
                    let mut wrong_identity = stat;
                    wrong_identity.st_ino = wrong_identity.st_ino.wrapping_add(1);
                    after = Ok(wrong_identity);
                }
            }
            OwnedArtifactRoot::from_created_with_operations(
                path,
                descriptor,
                expected,
                &mut |_, _| flags.clone(),
                &mut |_| before,
                &mut |_, _| restrict,
                &mut |_| after,
            )
        }

        #[test]
        fn creates_one_exact_configured_child_executor() {
            let (directory, capability) = invocation_capability();

            let executor = capability
                .create_artifact_executor()
                .expect("the configured child root must be created");

            let expected = directory
                .path()
                .join(format!("{CONFIGURED_ARTIFACT_ROOT_PREFIX}0"));
            let expected_absolute = absolute(&expected);
            let root_stat =
                fstat(&executor.root.directory).expect("the child root identity must remain");
            let path_stat = statat(CWD, &expected, AtFlags::SYMLINK_NOFOLLOW)
                .expect("the child root lexical identity must remain");
            let metadata = expected
                .metadata()
                .expect("the configured child root must remain");
            assert_eq!(executor.root.path, expected_absolute);
            assert_eq!(executor.root.identity, artifact_identity(&root_stat));
            assert_eq!(executor.root.identity, artifact_identity(&path_stat));
            assert!(metadata.is_dir());
            assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
            assert_eq!(metadata.ino(), root_stat.st_ino);
            assert!(
                fcntl_getfd(&executor.root.directory)
                    .expect("the child root flags must remain readable")
                    .contains(FdFlags::CLOEXEC)
            );
            assert_eq!(
                executor.aggregate_limit().get(),
                CONFIGURED_ARTIFACT_LIMIT_BYTES
            );
            assert_eq!(executor.used_bytes(), 0);
            let relative =
                RepositoryPath::parse("stdout").expect("the configured artifact path must parse");
            let local = NonZeroU64::new(CONFIGURED_ARTIFACT_LIMIT_BYTES)
                .expect("the configured artifact limit must be non-zero");
            let bound = executor.request(request("git", &["status"]), relative, local);
            assert!(executor.owns(bound.stdout()));
            let reopened = ProcessArtifactExecutor::new(expected_absolute, local)
                .expect("the unchanged child root must reopen independently");
            assert!(!reopened.owns(bound.stdout()));
        }

        pub(in crate::process) fn assert_created_root_setup_refusals(rotation: usize) {
            let mut cases = [
                (CreatedRootScenario::Flags, "must be close-on-exec"),
                (
                    CreatedRootScenario::InspectBefore,
                    "inspect configured artifact root",
                ),
                (
                    CreatedRootScenario::IdentityBefore,
                    "changed filesystem identity",
                ),
                (CreatedRootScenario::KindBefore, "not a directory"),
                (
                    CreatedRootScenario::Restrict,
                    "restrict configured artifact root",
                ),
                (
                    CreatedRootScenario::InspectAfter,
                    "reinspect configured artifact root",
                ),
                (CreatedRootScenario::ModeAfter, "must have mode"),
                (
                    CreatedRootScenario::IdentityAfter,
                    "changed filesystem identity",
                ),
            ];
            let case_count = cases.len();
            assert!(rotation < case_count);
            cases.rotate_left(rotation);

            for (scenario, expected) in cases {
                let error = created_root_result(scenario)
                    .expect_err("the injected created-root setup must refuse");
                assert!(
                    error.to_string().contains(expected),
                    "{error} must contain {expected:?}"
                );
            }

            refuses_missing_replaced_or_linked_lexical_invocation_roots();
        }

        #[test]
        fn refuses_invalid_or_overlong_configured_child_paths() {
            let parent = AbsolutePath::parse("/owned").expect("the parent must parse");

            let malformed = configured_artifact_path(&parent, "../outside")
                .expect_err("a traversal child name must refuse");
            let overlong = configured_artifact_path(
                &long_absolute(),
                &format!("{CONFIGURED_ARTIFACT_ROOT_PREFIX}0"),
            )
            .expect_err("a child beyond the path bound must refuse");

            for error in [malformed, overlong] {
                assert!(matches!(
                    error,
                    ArtifactCause::Io {
                        operation: "compose configured artifact root",
                        ..
                    }
                ));
            }
        }

        #[test]
        fn refuses_poisoned_or_exhausted_configured_child_allocation() {
            let (_poisoned_directory, poisoned) = invocation_capability();
            let panic = catch_unwind(AssertUnwindSafe(|| {
                let _held = poisoned
                    .child_setup
                    .lock()
                    .expect("the setup lock must begin healthy");
                panic!("poison the configured child setup lock");
            }));
            assert!(panic.is_err());
            let poisoned_error = poisoned
                .create_artifact_executor()
                .expect_err("the poisoned setup lock must refuse");

            let (_exhausted_directory, exhausted) = invocation_capability();
            exhausted.next_child.store(u64::MAX, Ordering::Release);
            let exhausted_error = exhausted
                .create_artifact_executor()
                .expect_err("the exhausted child sequence must refuse");

            assert!(matches!(
                poisoned_error,
                ArtifactCause::Io {
                    operation: "lock configured artifact-root setup",
                    ..
                }
            ));
            assert!(matches!(
                exhausted_error,
                ArtifactCause::Io {
                    operation: "allocate configured artifact root",
                    ..
                }
            ));
        }

        #[test]
        fn refuses_existing_or_unidentifiable_configured_child_roots() {
            let (existing_directory, existing) = invocation_capability();
            let child = existing_directory
                .path()
                .join(format!("{CONFIGURED_ARTIFACT_ROOT_PREFIX}0"));
            fs::create_dir_all(&child).expect("the conflicting child must exist");
            fs::set_permissions(&child, fs::Permissions::from_mode(0o700))
                .expect("the conflicting child must be owner-only");
            let existing_error = existing
                .create_artifact_executor()
                .expect_err("an existing configured child must refuse");

            let (removed_directory, removed) = invocation_capability();
            let removed_child = removed_directory
                .path()
                .join(format!("{CONFIGURED_ARTIFACT_ROOT_PREFIX}0"));
            let identification_error = removed
                .create_artifact_executor_with_transitions(
                    configured_artifact_path,
                    |created| {
                        fs::remove_dir(created)
                            .expect("the created child must be removed before inspection");
                    },
                    |_| {},
                    |_| {},
                )
                .expect_err("a vanished configured child must refuse inspection");

            assert!(matches!(
                existing_error,
                ArtifactCause::Io {
                    operation: "create configured artifact root",
                    ..
                }
            ));
            assert!(matches!(
                identification_error,
                ArtifactCause::Io {
                    operation: "identify configured artifact root",
                    ..
                }
            ));
            assert!(!removed_child.exists());
        }

        #[test]
        fn refuses_composition_kind_or_descriptor_drift_before_child_use() {
            let (_composition_directory, composition) = invocation_capability();
            let composition_error = composition
                .create_artifact_executor_with_transitions(
                    |_, _| {
                        Err(ArtifactCause::Io {
                            operation: "compose configured artifact root",
                            detail: "injected composition refusal".to_owned(),
                        })
                    },
                    |_| {},
                    |_| {},
                    |_| {},
                )
                .expect_err("a configured child composition refusal must remain exact");

            let (_kind_directory, kind) = invocation_capability();
            let kind_error = kind
                .create_artifact_executor_with_transitions(
                    configured_artifact_path,
                    |created| {
                        fs::remove_dir(created).expect("the created directory must be removable");
                        fs::File::create(created)
                            .expect("the regular-file replacement must be creatable");
                    },
                    |_| {},
                    |_| {},
                )
                .expect_err("a non-directory configured child must refuse");

            let (_flags_directory, flags) = invocation_capability();
            let flags_error = flags
                .create_artifact_executor_with_transitions(
                    configured_artifact_path,
                    |_| {},
                    |_| {},
                    |descriptor| {
                        fcntl_setfd(descriptor, FdFlags::empty())
                            .expect("the close-on-exec flag must be removable");
                    },
                )
                .expect_err("a descriptor without close-on-exec must refuse");

            assert!(matches!(
                composition_error,
                ArtifactCause::Io {
                    operation: "compose configured artifact root",
                    ..
                }
            ));
            assert!(matches!(kind_error, ArtifactCause::NotDirectory { .. }));
            assert!(matches!(
                flags_error,
                ArtifactCause::MissingCloseOnExec { .. }
            ));
        }

        #[test]
        fn retains_created_residue_after_between_create_and_open_replacement() {
            let (directory, capability) = invocation_capability();
            let outside = tempfile::tempdir().expect("the outside root must exist");
            let child = directory
                .path()
                .join(format!("{CONFIGURED_ARTIFACT_ROOT_PREFIX}0"));
            let retained = directory.path().join("retained-created-root");

            let error = capability
                .create_artifact_executor_with_transitions(
                    configured_artifact_path,
                    |_| {},
                    |created| {
                        fs::rename(created, &retained)
                            .expect("the identified child root must move");
                        symlink(outside.path(), created)
                            .expect("the replacement must point outside");
                    },
                    |_| {},
                )
                .expect_err("the replacement must refuse before executor construction");

            assert_eq!(
                error,
                ArtifactCause::Symlink {
                    path: child.clone()
                }
            );
            assert!(retained.is_dir());
            assert!(child.is_symlink());
            assert_eq!(
                outside
                    .path()
                    .read_dir()
                    .expect("the outside inventory must remain readable")
                    .count(),
                0
            );
        }

        #[test]
        fn serializes_distinct_configured_child_roots_and_budgets() {
            let (directory, capability) = invocation_capability();
            let shared_capability = Arc::new(capability);
            let start = Arc::new(Barrier::new(3));
            let mut children = Vec::new();
            let child_count: usize = 2;
            for _child in 0..child_count {
                let child_capability = Arc::clone(&shared_capability);
                let child_start = Arc::clone(&start);
                children.push(thread::spawn(move || {
                    child_start.wait();
                    let executor = child_capability
                        .create_artifact_executor()
                        .expect("the serialized child root must be created");
                    (
                        executor.root.path.to_string(),
                        executor.aggregate_limit().get(),
                        executor.used_bytes(),
                    )
                }));
            }
            start.wait();
            let mut results = children
                .into_iter()
                .map(|child| child.join().expect("the creation thread must finish"))
                .collect::<Vec<_>>();
            results.sort();

            let child_indices: [usize; 2] = [0, 1];
            assert_eq!(
                results,
                child_indices.map(|index| {
                    (
                        absolute(
                            &directory
                                .path()
                                .join(format!("{CONFIGURED_ARTIFACT_ROOT_PREFIX}{index}")),
                        )
                        .to_string(),
                        CONFIGURED_ARTIFACT_LIMIT_BYTES,
                        0,
                    )
                })
            );
        }

        pub(in crate::process) fn assert_configured_child_transition_refusals() {
            refuses_configured_child_creation_after_root_mode_drift();
            refuses_poisoned_or_exhausted_configured_child_allocation();
            refuses_existing_or_unidentifiable_configured_child_roots();
            refuses_composition_kind_or_descriptor_drift_before_child_use();
            retains_created_residue_after_between_create_and_open_replacement();
        }

        #[test]
        fn refuses_configured_child_creation_after_root_mode_drift() {
            let (directory, capability) = invocation_capability();
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("the invocation root mode must drift");

            let error = capability
                .create_artifact_executor()
                .expect_err("the drifted invocation authority must refuse");

            assert_eq!(
                error,
                ArtifactCause::WrongMode {
                    path: directory.path().to_path_buf(),
                    expected: 0o700,
                    actual: 0o755,
                }
            );
            assert_eq!(
                directory
                    .path()
                    .read_dir()
                    .expect("the refused root inventory must remain readable")
                    .count(),
                0
            );
        }

        fn refuses_missing_replaced_or_linked_lexical_invocation_roots() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let missing = parent.path().join("missing");
            let retained_missing = parent.path().join("retained-missing");
            fs::create_dir_all(&missing).expect("the missing fixture root must exist initially");
            fs::set_permissions(&missing, fs::Permissions::from_mode(0o700))
                .expect("the missing fixture root must be owner-only");
            let missing_capability = OwnedRootIdentity::capture(absolute(&missing))
                .expect("the missing fixture capability must open");
            fs::rename(&missing, &retained_missing)
                .expect("the lexical root must move out of place");

            let missing_error = missing_capability
                .create_artifact_executor()
                .expect_err("a missing lexical root must refuse");

            let replaced = parent.path().join("replaced");
            let retained_replaced = parent.path().join("retained-replaced");
            fs::create_dir_all(&replaced)
                .expect("the replacement fixture root must exist initially");
            fs::set_permissions(&replaced, fs::Permissions::from_mode(0o700))
                .expect("the replacement fixture root must be owner-only");
            let replaced_capability = OwnedRootIdentity::capture(absolute(&replaced))
                .expect("the replacement fixture capability must open");
            fs::rename(&replaced, &retained_replaced)
                .expect("the original root must move out of place");
            fs::create_dir_all(&replaced).expect("the distinct replacement root must exist");
            fs::set_permissions(&replaced, fs::Permissions::from_mode(0o700))
                .expect("the distinct replacement root must be owner-only");

            let replaced_error = replaced_capability
                .create_artifact_executor()
                .expect_err("a distinct lexical replacement must refuse");

            let wrong_mode = parent.path().join("wrong-mode");
            let retained_wrong_mode = parent.path().join("retained-wrong-mode");
            fs::create_dir_all(&wrong_mode).expect("the mode fixture root must exist initially");
            fs::set_permissions(&wrong_mode, fs::Permissions::from_mode(0o700))
                .expect("the mode fixture root must begin owner-only");
            let wrong_mode_capability = OwnedRootIdentity::capture(absolute(&wrong_mode))
                .expect("the mode fixture capability must open");
            fs::rename(&wrong_mode, &retained_wrong_mode)
                .expect("the original mode fixture must move out of place");
            fs::create_dir_all(&wrong_mode).expect("the wrong-mode replacement must exist");
            fs::set_permissions(&wrong_mode, fs::Permissions::from_mode(0o755))
                .expect("the lexical replacement mode must drift");

            let wrong_mode_error = wrong_mode_capability
                .create_artifact_executor()
                .expect_err("a wrong-mode lexical replacement must refuse");

            let linked = parent.path().join("linked");
            let retained_linked = parent.path().join("retained-linked");
            fs::create_dir_all(&linked).expect("the linked fixture root must exist initially");
            fs::set_permissions(&linked, fs::Permissions::from_mode(0o700))
                .expect("the linked fixture root must be owner-only");
            let linked_capability = OwnedRootIdentity::capture(absolute(&linked))
                .expect("the linked fixture capability must open");
            fs::rename(&linked, &retained_linked)
                .expect("the original linked fixture must move out of place");
            symlink(&retained_linked, &linked)
                .expect("the lexical replacement must be a symbolic link");

            let linked_error = linked_capability
                .create_artifact_executor()
                .expect_err("a symbolic-link lexical replacement must refuse");

            assert!(matches!(
                missing_error,
                ArtifactCause::Io {
                    operation: "revalidate configured artifact parent",
                    ..
                }
            ));
            assert_eq!(
                replaced_error,
                ArtifactCause::IdentityChanged { path: replaced }
            );
            assert_eq!(
                wrong_mode_error,
                ArtifactCause::WrongMode {
                    path: wrong_mode,
                    expected: 0o700,
                    actual: 0o755,
                }
            );
            assert_eq!(linked_error, ArtifactCause::Symlink { path: linked });
        }

        #[test]
        fn opens_one_owner_only_root_capability() {
            let directory = tempfile::tempdir().expect("the owned root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root must be owner-only");
            let path = absolute(directory.path());

            let root =
                OwnedArtifactRoot::open(path.clone()).expect("the owned root descriptor must open");

            assert_eq!(root.path, path);
            assert_eq!(
                root.identity,
                artifact_identity(
                    &fstat(&root.directory).expect("the root identity must remain readable")
                )
            );
            assert!(
                fcntl_getfd(&root.directory)
                    .expect("the root flags must remain readable")
                    .contains(FdFlags::CLOEXEC)
            );
        }

        fn creates_one_owner_only_leaf_beneath_owner_only_parents() {
            let (directory, root) = root();
            let artifact = target(&root, "lists/global.json");

            let mut file = root
                .create_new(&artifact)
                .expect("the artifact leaf must be created once");
            file.write_all(b"complete")
                .expect("the complete bytes must be writable");

            assert_eq!(
                fs::read(artifact.path()).expect("the artifact must remain readable"),
                b"complete"
            );
            assert_eq!(
                fs::metadata(directory.path().join("lists"))
                    .expect("the created parent must remain")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                file.metadata()
                    .expect("the retained leaf identity must remain")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert!(
                fcntl_getfd(&file)
                    .expect("the leaf flags must remain readable")
                    .contains(FdFlags::CLOEXEC)
            );
        }

        fn refuses_an_existing_leaf_without_changing_it() {
            let (_directory, root) = root();
            let artifact = target(&root, "listing.json");
            fs::write(artifact.path(), b"existing").expect("the existing leaf must exist");

            let error = root
                .create_new(&artifact)
                .expect_err("the existing leaf must refuse");

            assert_eq!(
                error,
                ArtifactCause::Existing {
                    path: artifact.path().to_path_buf()
                }
            );
            assert_eq!(
                fs::read(artifact.path()).expect("the existing leaf must remain readable"),
                b"existing"
            );
        }

        #[test]
        fn refuses_a_symbolic_link_root() {
            let parent = tempfile::tempdir().expect("the parent must exist");
            let outside = tempfile::tempdir().expect("the outside root must exist");
            let link = parent.path().join("owned");
            symlink(outside.path(), &link).expect("the root link must exist");

            let error = OwnedArtifactRoot::open(absolute(&link))
                .expect_err("the symbolic root must refuse");

            assert_eq!(error, ArtifactCause::Symlink { path: link });
        }

        #[test]
        fn refuses_a_symbolic_link_parent() {
            let (directory, root) = root();
            let outside = tempfile::tempdir().expect("the outside root must exist");
            let parent = directory.path().join("lists");
            symlink(outside.path(), &parent).expect("the parent link must exist");
            let artifact = target(&root, "lists/global.json");

            let error = root
                .create_new(&artifact)
                .expect_err("the symbolic parent must refuse");

            assert_eq!(error, ArtifactCause::Symlink { path: parent });
            assert!(!outside.path().join("global.json").exists());
        }

        #[test]
        fn refuses_a_symbolic_link_leaf_without_changing_its_target() {
            let (directory, root) = root();
            let outside = directory.path().join("outside.json");
            fs::write(&outside, b"sentinel").expect("the outside sentinel must exist");
            let leaf = directory.path().join("listing.json");
            symlink(&outside, &leaf).expect("the leaf link must exist");
            let artifact = target(&root, "listing.json");

            let error = root
                .create_new(&artifact)
                .expect_err("the symbolic leaf must refuse");

            assert_eq!(error, ArtifactCause::Symlink { path: leaf });
            assert_eq!(
                fs::read(outside).expect("the outside sentinel must remain readable"),
                b"sentinel"
            );
        }

        #[test]
        fn refuses_a_non_directory_parent() {
            let (directory, root) = root();
            let parent = directory.path().join("lists");
            fs::write(&parent, b"not a directory").expect("the blocking file must exist");
            let artifact = target(&root, "lists/global.json");

            let error = root
                .create_new(&artifact)
                .expect_err("the non-directory parent must refuse");

            assert_eq!(error, ArtifactCause::NotDirectory { path: parent });
        }

        #[test]
        fn refuses_a_between_mkdir_and_open_parent_replacement() {
            let (directory, root) = root();
            let artifact = target(&root, "created/listing.json");
            let mut prepared = super::super::PreparedArtifactParent::new(
                &root,
                &artifact,
                root.setup
                    .lock()
                    .expect("the artifact setup guard must lock"),
            );
            let retained = directory.path().join("retained-created");
            let replacement = directory.path().join("created");

            let primary = prepared
                .open_or_create_parent_with_transition("created", &mut |created| {
                    fs::rename(created, &retained).expect("the just-created parent must move");
                    fs::create_dir_all(created).expect("the replacement parent must exist");
                    fs::set_permissions(created, fs::Permissions::from_mode(0o755))
                        .expect("the replacement mode must remain distinguishable");
                    fs::write(created.join("sentinel"), b"replacement")
                        .expect("the replacement sentinel must exist");
                })
                .expect_err("the completed namespace replacement must refuse");
            let error = prepared.rollback(primary);
            drop(prepared);

            let ArtifactCause::Rollback {
                primary: actual_primary,
                first_refusal,
                additional_refusals,
            } = error
            else {
                panic!("the replacement must preserve primary and rollback evidence");
            };
            assert_eq!(
                *actual_primary,
                ArtifactCause::IdentityChanged {
                    path: replacement.clone(),
                }
            );
            assert_eq!(first_refusal.operation, "match created artifact entry");
            assert!(additional_refusals.is_empty());
            assert_eq!(
                fs::read(replacement.join("sentinel"))
                    .expect("the replacement sentinel must remain"),
                b"replacement"
            );
            assert_eq!(
                fs::metadata(&replacement)
                    .expect("the replacement must remain")
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
            assert!(retained.is_dir());
        }

        fn refuses_an_unledgered_existing_parent_without_changing_its_mode() {
            let (directory, root) = root();
            let parent = directory.path().join("lists");
            fs::create_dir_all(&parent).expect("the unledgered parent must exist");
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755))
                .expect("the unledgered parent mode must broaden");
            let artifact = target(&root, "lists/global.json");

            let error = root
                .create_new(&artifact)
                .expect_err("the unledgered parent must refuse");

            assert_eq!(
                error,
                ArtifactCause::UnownedParent {
                    path: parent.clone()
                }
            );
            assert_eq!(
                fs::metadata(parent)
                    .expect("the unledgered parent must remain")
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
            assert!(!artifact.path().exists());
        }

        #[test]
        fn refuses_a_path_minted_by_a_foreign_root_before_mutation() {
            let (_first_directory, first) = root();
            let (_second_directory, second) = root();
            let artifact = target(&first, "listing.json");

            let error = second
                .create_new(&artifact)
                .expect_err("the foreign root must refuse");

            assert_eq!(
                error,
                ArtifactCause::ForeignRoot {
                    expected: PathBuf::from(second.path.to_string()),
                    actual: PathBuf::from(first.path.to_string()),
                }
            );
            assert!(!artifact.path().exists());
        }

        #[test]
        fn refuses_a_path_minted_by_a_dropped_root_instance() {
            let (directory, first) = root();
            let artifact = target(&first, "listing.json");
            let path = first.path.clone();
            drop(first);
            let rebound =
                OwnedArtifactRoot::open(path).expect("the unchanged physical root must reopen");

            let error = rebound
                .create_new(&artifact)
                .expect_err("the stale root-instance token must refuse");

            assert_eq!(
                error,
                ArtifactCause::ForeignRoot {
                    expected: directory.path().to_path_buf(),
                    actual: directory.path().to_path_buf(),
                }
            );
            assert!(!artifact.path().exists());
        }

        #[test]
        fn refuses_a_root_with_a_broader_mode() {
            let directory = tempfile::tempdir().expect("the owned root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("the test root mode must broaden");

            let error = OwnedArtifactRoot::open(absolute(directory.path()))
                .expect_err("the broader root mode must refuse");

            assert_eq!(
                error,
                ArtifactCause::WrongMode {
                    path: directory.path().to_path_buf(),
                    expected: 0o700,
                    actual: 0o755,
                }
            );
        }

        #[test]
        fn refuses_root_mode_drift_before_creation() {
            let (directory, root) = root();
            let artifact = target(&root, "listing.json");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("the retained root mode must drift");

            let error = root
                .create_new(&artifact)
                .expect_err("the drifted root invariant must refuse");

            assert_eq!(
                error,
                ArtifactCause::WrongMode {
                    path: directory.path().to_path_buf(),
                    expected: 0o700,
                    actual: 0o755,
                }
            );
            assert!(!artifact.path().exists());
        }

        #[test]
        fn classifies_the_platform_independent_foreign_owner_refusal() {
            // A non-privileged test cannot deterministically create a
            // production directory owned by another UID. This pure boundary
            // witness classifies the otherwise platform-impossible case.
            let path = Path::new("/owned");

            let error = verify_owner(path, 42, 41).expect_err("the foreign owner must refuse");

            assert_eq!(
                error,
                ArtifactCause::WrongOwner {
                    path: path.to_path_buf(),
                    expected: 41,
                    actual: 42,
                }
            );
        }

        #[test]
        fn a_swapped_root_path_cannot_redirect_creation() {
            let (directory, root) = root();
            let outside = tempfile::tempdir().expect("the outside root must exist");
            let sentinel = outside.path().join("sentinel");
            fs::write(&sentinel, b"outside").expect("the outside sentinel must exist");
            let original = directory.path().to_path_buf();
            let retained = original.with_extension("retained");
            fs::rename(&original, &retained).expect("the opened root must move");
            symlink(outside.path(), &original).expect("the diagnostic root must redirect");
            let artifact = target(&root, "listing.json");

            let mut file = root
                .create_new(&artifact)
                .expect("the retained root descriptor must remain authoritative");
            file.write_all(b"confined")
                .expect("the confined bytes must be writable");

            assert_eq!(
                fs::read(retained.join("listing.json"))
                    .expect("the retained root must receive the leaf"),
                b"confined"
            );
            assert!(!outside.path().join("listing.json").exists());
            assert_eq!(
                fs::read(&sentinel).expect("the outside sentinel must remain readable"),
                b"outside"
            );
            fs::remove_file(&original).expect("the diagnostic link must clean up");
            fs::remove_dir_all(retained).expect("the retained root must clean up");
        }

        #[test]
        fn a_swapped_parent_path_cannot_redirect_creation() {
            let (directory, root) = root();
            let outside = tempfile::tempdir().expect("the outside root must exist");
            let sentinel = outside.path().join("sentinel");
            fs::write(&sentinel, b"outside").expect("the outside sentinel must exist");
            let original = directory.path().join("lists");
            let seed = target(&root, "lists/seed.json");
            root.create_new(&seed)
                .expect("the invocation must create and ledger the parent");
            let retained = directory.path().join("retained-lists");
            let artifact = target(&root, "lists/global.json");
            let mut file = {
                let prepared = root
                    .prepare_parent(&artifact)
                    .expect("the parent descriptor must prepare");
                fs::rename(&original, &retained).expect("the bound parent must move");
                symlink(outside.path(), &original).expect("the ambient parent must redirect");
                prepared
                    .create_leaf()
                    .expect("the retained parent descriptor must remain authoritative")
            };
            file.write_all(b"confined")
                .expect("the confined bytes must be writable");

            assert_eq!(
                fs::read(retained.join("global.json"))
                    .expect("the retained parent must receive the leaf"),
                b"confined"
            );
            assert!(!outside.path().join("global.json").exists());
            assert_eq!(
                fs::read(sentinel).expect("the outside sentinel must remain readable"),
                b"outside"
            );
        }

        fn refuses_prepared_parent_mode_drift_before_leaf_creation() {
            let (directory, root) = root();
            let seed = target(&root, "lists/seed.json");
            root.create_new(&seed)
                .expect("the invocation must create and ledger the parent");
            let artifact = target(&root, "lists/global.json");
            let parent = directory.path().join("lists");
            let error = {
                let prepared = root
                    .prepare_parent(&artifact)
                    .expect("the retained parent must prepare");
                fs::set_permissions(&parent, fs::Permissions::from_mode(0o755))
                    .expect("the retained parent mode must drift");
                prepared
                    .create_leaf()
                    .expect_err("the drifted parent invariant must refuse")
            };

            assert_eq!(
                error,
                ArtifactCause::WrongMode {
                    path: parent,
                    expected: 0o700,
                    actual: 0o755,
                }
            );
            assert!(!artifact.path().exists());
        }

        #[test]
        fn serializes_concurrent_creation_through_one_root_instance() {
            let (directory, opened_root) = root();
            let shared_root = Arc::new(opened_root);
            let start = Arc::new(Barrier::new(3));
            let mut children = Vec::new();
            for name in ["lists/one.json", "lists/two.json"] {
                let child_root = Arc::clone(&shared_root);
                let child_start = Arc::clone(&start);
                children.push(thread::spawn(move || {
                    let artifact = target(&child_root, name);
                    child_start.wait();
                    child_root
                        .create_new(&artifact)
                        .expect("serialized same-root creation must succeed");
                }));
            }
            start.wait();

            for child in children {
                child.join().expect("the creation thread must finish");
            }

            assert!(directory.path().join("lists/one.json").is_file());
            assert!(directory.path().join("lists/two.json").is_file());
        }

        #[test]
        fn a_replaced_leaf_path_cannot_replace_the_retained_descriptor() {
            let (directory, root) = root();
            let artifact = target(&root, "listing.json");
            let mut file = root
                .create_new(&artifact)
                .expect("the artifact leaf must be created");
            file.write_all(b"original")
                .expect("the original bytes must be writable");
            let retained = directory.path().join("retained.json");
            fs::rename(artifact.path(), &retained).expect("the created leaf must move");
            fs::write(artifact.path(), b"replacement").expect("the ambient replacement must exist");
            file.seek(SeekFrom::Start(0))
                .expect("the retained descriptor must rewind");
            let bytes = read_to_string(file).expect("the retained descriptor must remain readable");

            assert_eq!(bytes, "original");
            assert_eq!(
                fs::read(artifact.path()).expect("the replacement must remain readable"),
                b"replacement"
            );
        }

        #[test]
        fn refuses_an_unexpected_link_count() {
            let path = Path::new("/owned/listing.json");

            let error =
                verify_link_count(path, 2, 1).expect_err("the unexpected link count must refuse");

            assert_eq!(
                error,
                ArtifactCause::WrongLinkCount {
                    path: path.to_path_buf(),
                    expected: 1,
                    actual: 2,
                }
            );
        }

        fn rolls_back_setup_when_the_created_leaf_gains_an_extra_link() {
            let (directory, root) = root();
            let artifact = target(&root, "created/listing.json");
            let alias = directory.path().join("alias.json");
            let error = {
                let prepared = root
                    .prepare_parent(&artifact)
                    .expect("the created parent must prepare");
                prepared
                    .create_leaf_with_transition(&mut |created| {
                        fs::hard_link(created, &alias)
                            .expect("the deterministic extra link must be created");
                    })
                    .expect_err("the production leaf proof must reject two links")
            };

            assert_eq!(
                error,
                ArtifactCause::WrongLinkCount {
                    path: artifact.path().to_path_buf(),
                    expected: 1,
                    actual: 2,
                }
            );
            assert!(!artifact.path().exists());
            assert!(!directory.path().join("created").exists());
            assert_eq!(
                fs::read(&alias).expect("the external hard link must remain readable"),
                b""
            );
        }

        #[test]
        fn refuses_a_rebound_parent_from_the_invocation_ledger() {
            let (directory, root) = root();
            let first = target(&root, "lists/one.json");
            root.create_new(&first)
                .expect("the first parent binding must succeed");
            let original = directory.path().join("lists");
            fs::remove_file(first.path()).expect("the first leaf must be removable");
            fs::remove_dir(&original)
                .expect("the open ledger descriptor must permit removing its name");
            fs::create_dir_all(&original).expect("the replacement parent must exist");
            fs::set_permissions(&original, fs::Permissions::from_mode(0o700))
                .expect("the replacement mode must not be the refusal reason");
            let second = target(&root, "lists/two.json");

            let error = root
                .create_new(&second)
                .expect_err("the replacement parent identity must refuse");

            assert_eq!(error, ArtifactCause::IdentityChanged { path: original });
            assert!(!second.path().exists());
        }

        #[test]
        fn rolls_back_only_the_new_parent_after_a_setup_refusal() {
            let (directory, root) = root();
            let artifact = target(&root, "created/listing.json");
            let prepared = root
                .prepare_parent(&artifact)
                .expect("the new parent must prepare");
            let primary = ArtifactCause::Io {
                operation: "test setup",
                detail: "refused".to_owned(),
            };

            let error = prepared.rollback(primary.clone());
            drop(prepared);

            assert_eq!(error, primary);
            assert!(!directory.path().join("created").exists());
        }

        #[test]
        fn retains_primary_and_descriptor_relative_rollback_refusal() {
            let (directory, root) = root();
            let artifact = target(&root, "created/listing.json");
            let prepared = root
                .prepare_parent(&artifact)
                .expect("the new parent must prepare");
            let created = directory.path().join("created");
            fs::write(created.join("intruder"), b"sentinel")
                .expect("the rollback blocker must exist");
            let primary = ArtifactCause::Io {
                operation: "test setup",
                detail: "refused".to_owned(),
            };

            let error = prepared.rollback(primary.clone());
            drop(prepared);

            let ArtifactCause::Rollback {
                primary: actual,
                first_refusal,
                additional_refusals,
            } = error
            else {
                panic!("the rollback refusal must preserve both causes");
            };
            assert_eq!(*actual, primary);
            assert!(additional_refusals.is_empty());
            assert_eq!(first_refusal.operation, "remove created artifact parent");
            assert_eq!(first_refusal.path, created);
            assert_eq!(
                fs::read(directory.path().join("created/intruder"))
                    .expect("the unowned blocker must remain"),
                b"sentinel"
            );
        }

        #[test]
        fn prepared_parent_descriptor_is_close_on_exec() {
            let (_directory, root) = root();
            let artifact = target(&root, "lists/global.json");
            let prepared = root
                .prepare_parent(&artifact)
                .expect("the artifact parent must prepare");

            let flags = fcntl_getfd(prepared.current_parent())
                .expect("the parent descriptor flags must remain readable");
            drop(prepared);

            assert!(flags.contains(FdFlags::CLOEXEC));
            assert_eq!(
                Mode::from_raw_mode(ARTIFACT_DIRECTORY_MODE).as_raw_mode(),
                ARTIFACT_DIRECTORY_MODE
            );
        }

        #[test]
        fn names_every_closed_filesystem_kind() {
            let cases = [
                (FileType::RegularFile, "regular file"),
                (FileType::Directory, "directory"),
                (FileType::Symlink, "symbolic link"),
                (FileType::Fifo, "FIFO"),
                (FileType::Socket, "socket"),
                (FileType::CharacterDevice, "character device"),
                (FileType::BlockDevice, "block device"),
                (FileType::Unknown, "unknown filesystem object"),
            ];

            let found = cases.map(|(kind, _expected)| artifact_kind(kind));
            let expected = cases.map(|(_kind, expected)| expected);

            assert_eq!(found, expected);
        }

        #[test]
        fn classifies_unresolved_root_and_component_opens() {
            let (directory, root) = root();
            let missing = directory.path().join("missing");

            let root_cause = root_open_cause(&missing, Errno::IO);
            let component_cause = component_open_cause(
                root.directory.as_fd(),
                "missing",
                &missing,
                "open artifact parent",
                ArtifactComponent::Parent,
                Errno::IO,
            );

            assert_eq!(
                root_cause,
                ArtifactCause::Io {
                    operation: "open artifact root",
                    detail: Errno::IO.to_string(),
                }
            );
            assert_eq!(
                component_cause,
                ArtifactCause::Io {
                    operation: "open artifact parent",
                    detail: Errno::IO.to_string(),
                }
            );
        }

        fn retains_injected_root_and_descriptor_inspection_failures() {
            let (directory, root) = root();
            let path = absolute(directory.path());
            let flag_error = OwnedArtifactRoot::open_with_inspection(
                path.clone(),
                &mut |_descriptor, display| {
                    Err(ArtifactCause::MissingCloseOnExec {
                        path: display.to_path_buf(),
                    })
                },
                &mut |descriptor| fstat(descriptor),
            )
            .expect_err("an injected root flag refusal must be retained");
            let stat_error = OwnedArtifactRoot::open_with_inspection(
                path,
                &mut |descriptor, display| verify_cloexec(descriptor, display),
                &mut |_descriptor| Err(Errno::BADF),
            )
            .expect_err("an injected root inspection failure must be retained");
            let capability_error = verify_directory_capability_with_inspection(
                &root.directory,
                root.identity,
                directory.path(),
                &mut |_descriptor| Err(Errno::BADF),
            )
            .expect_err("an injected capability inspection failure must be retained");
            let non_cloexec = root
                .directory
                .try_clone()
                .expect("the retained root descriptor must clone");
            fcntl_setfd(&non_cloexec, FdFlags::empty())
                .expect("the cloned descriptor flags must clear");
            let capability_flag_error = verify_directory_capability_with_inspection(
                &non_cloexec,
                root.identity,
                directory.path(),
                &mut |descriptor| fstat(descriptor),
            )
            .expect_err("a capability without close-on-exec must refuse");
            let descriptor_flags_error = verify_cloexec_with_inspection(
                &root.directory,
                directory.path(),
                &mut |_descriptor| Err(Errno::BADF),
            )
            .expect_err("an injected flag inspection failure must be retained");

            assert!(matches!(
                flag_error,
                ArtifactCause::MissingCloseOnExec { .. }
            ));
            assert_eq!(
                capability_flag_error,
                ArtifactCause::MissingCloseOnExec {
                    path: directory.path().to_path_buf()
                }
            );
            for (error, operation) in [
                (stat_error, "inspect artifact root"),
                (capability_error, "reinspect artifact directory capability"),
                (descriptor_flags_error, "inspect artifact descriptor flags"),
            ] {
                assert_eq!(
                    error,
                    ArtifactCause::Io {
                        operation,
                        detail: Errno::BADF.to_string(),
                    }
                );
            }
        }

        #[test]
        fn retains_injected_parent_descriptor_retention_failures() {
            let (directory, root) = root();
            let display = directory.path().join("parent");
            let identity = root.identity;
            let pin_error = root
                .pin_parent_with_retain(
                    Path::new("parent"),
                    &display,
                    &root.directory,
                    identity,
                    true,
                    &mut |_descriptor| Err(IoError::other("retain refused")),
                )
                .expect_err("an injected ledger retention failure must be retained");
            let cloexec_error = root
                .pin_parent_with_retain(
                    Path::new("parent"),
                    &display,
                    &root.directory,
                    identity,
                    true,
                    &mut |descriptor| {
                        let retained = descriptor.try_clone()?;
                        fcntl_setfd(&retained, FdFlags::empty())?;
                        Ok(retained)
                    },
                )
                .expect_err("a retained descriptor without close-on-exec must refuse");
            let artifact = target(&root, "leaf");
            let prepared = PreparedArtifactParent::new(
                &root,
                &artifact,
                root.setup
                    .lock()
                    .expect("the setup lock must remain healthy"),
            );
            let rollback_error = prepared
                .retain_current_parent_with(&mut |_descriptor| {
                    Err(IoError::other("rollback retain refused"))
                })
                .expect_err("an injected rollback retention failure must be retained");
            drop(prepared);

            assert!(matches!(
                pin_error,
                ArtifactCause::Io {
                    operation: "retain artifact parent",
                    ..
                }
            ));
            assert_eq!(
                cloexec_error,
                ArtifactCause::MissingCloseOnExec { path: display }
            );
            assert!(matches!(
                rollback_error,
                ArtifactCause::Io {
                    operation: "retain artifact rollback parent",
                    ..
                }
            ));
        }

        #[test]
        fn retains_injected_parent_creation_operation_failures() {
            let (directory, root) = root();
            let artifact = target(&root, "missing/leaf");
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut prepared = prepared_at(&root, &artifact, "missing");
            let retain_error = prepared
                .create_missing_parent_with_operations(
                    "missing",
                    flags,
                    &mut |_| {},
                    &mut |_descriptor| Err(IoError::other("retain refused")),
                    &mut |parent, child_segment, mode| mkdirat(parent, child_segment, mode),
                    &mut |parent, child_segment, lookup_flags| {
                        statat(parent, child_segment, lookup_flags)
                    },
                )
                .expect_err("an injected rollback retention failure must be retained");
            let create_error = prepared
                .create_missing_parent_with_operations(
                    "missing",
                    flags,
                    &mut |_| {},
                    &mut |descriptor| descriptor.try_clone_to_owned(),
                    &mut |_parent, _segment, _mode| Err(Errno::IO),
                    &mut |parent, child_segment, lookup_flags| {
                        statat(parent, child_segment, lookup_flags)
                    },
                )
                .expect_err("an injected mkdir failure must be retained");
            let inspect_error = prepared
                .create_missing_parent_with_operations(
                    "missing",
                    flags,
                    &mut |_| {},
                    &mut |descriptor| descriptor.try_clone_to_owned(),
                    &mut |parent, child_segment, mode| mkdirat(parent, child_segment, mode),
                    &mut |_parent, _segment, _flags| Err(Errno::BADF),
                )
                .expect_err("an injected created-parent inspection failure must be retained");
            drop(prepared);

            assert!(matches!(
                retain_error,
                ArtifactCause::Io {
                    operation: "retain artifact rollback parent",
                    ..
                }
            ));
            assert_eq!(
                create_error,
                ArtifactCause::Io {
                    operation: "create artifact parent",
                    detail: Errno::IO.to_string(),
                }
            );
            assert_eq!(
                inspect_error,
                ArtifactCause::Io {
                    operation: "identify created artifact parent",
                    detail: Errno::BADF.to_string(),
                }
            );
            assert!(directory.path().join("missing").is_dir());
        }

        #[test]
        fn recognizes_existing_and_foreign_created_parents() {
            let (directory, root) = root();
            let existing = directory.path().join("existing");
            fs::create_dir_all(&existing).expect("the existing parent must exist");
            fs::set_permissions(&existing, fs::Permissions::from_mode(0o700))
                .expect("the existing parent must be owner-only");
            let existing_artifact = target(&root, "existing/leaf");
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut existing_prepared = prepared_at(&root, &existing_artifact, "existing");
            let opening = existing_prepared
                .create_missing_parent_with_operations(
                    "existing",
                    flags,
                    &mut |_| {},
                    &mut |descriptor| descriptor.try_clone_to_owned(),
                    &mut |_parent, _segment, _mode| Err(Errno::EXIST),
                    &mut |parent, child_segment, lookup_flags| {
                        statat(parent, child_segment, lookup_flags)
                    },
                )
                .expect("a completed concurrent creation must be treated as existing");
            assert!(!opening.created);
            drop(opening);
            drop(existing_prepared);

            let foreign_artifact = target(&root, "foreign/leaf");
            let mut foreign_prepared = prepared_at(&root, &foreign_artifact, "foreign");
            let owner_error = foreign_prepared
                .create_missing_parent_with_operations(
                    "foreign",
                    flags,
                    &mut |_| {},
                    &mut |descriptor| descriptor.try_clone_to_owned(),
                    &mut |parent, child_segment, mode| mkdirat(parent, child_segment, mode),
                    &mut |parent, child_segment, lookup_flags| {
                        let mut stat = statat(parent, child_segment, lookup_flags)?;
                        stat.st_uid = stat.st_uid.wrapping_add(1);
                        Ok(stat)
                    },
                )
                .expect_err("a foreign-created parent must refuse");
            drop(foreign_prepared);

            assert!(matches!(owner_error, ArtifactCause::WrongOwner { .. }));
        }

        fn retains_parent_descriptor_verification_failures() {
            let (_flag_directory, flag_root) = root();
            let flag_artifact = target(&flag_root, "flag/leaf");
            let mut flag_prepared = prepared_at(&flag_root, &flag_artifact, "flag");
            let flag_descriptor = flag_root
                .directory
                .try_clone()
                .expect("the root descriptor must clone");
            fcntl_setfd(&flag_descriptor, FdFlags::empty()).expect("the opening flags must clear");
            let flag_error = flag_prepared
                .verify_and_pin_parent(ArtifactParentOpening {
                    directory: flag_descriptor,
                    created: false,
                })
                .expect_err("a parent without close-on-exec must refuse");
            drop(flag_prepared);

            let (_inspect_directory, inspect_root) = root();
            let inspect_artifact = target(&inspect_root, "inspect/leaf");
            let (mut inspect_prepared, inspect_opening) =
                created_opening(&inspect_root, &inspect_artifact, "inspect");
            let inspect_error = inspect_prepared
                .verify_and_pin_parent_with_operations(
                    inspect_opening,
                    &mut |_descriptor| Err(Errno::BADF),
                    &mut |descriptor, mode| fchmod(descriptor, mode),
                    &mut |descriptor| fstat(descriptor),
                )
                .expect_err("an injected initial inspection failure must be retained");
            drop(inspect_prepared);

            let (_owner_directory, owner_root) = root();
            let owner_artifact = target(&owner_root, "owner/leaf");
            let (mut owner_prepared, owner_opening) =
                created_opening(&owner_root, &owner_artifact, "owner");
            let owner_error = owner_prepared
                .verify_and_pin_parent_with_operations(
                    owner_opening,
                    &mut |descriptor| {
                        let mut stat = fstat(descriptor)?;
                        stat.st_uid = stat.st_uid.wrapping_add(1);
                        Ok(stat)
                    },
                    &mut |descriptor, mode| fchmod(descriptor, mode),
                    &mut |descriptor| fstat(descriptor),
                )
                .expect_err("a foreign opened parent must refuse");
            drop(owner_prepared);

            assert!(matches!(
                flag_error,
                ArtifactCause::MissingCloseOnExec { .. }
            ));
            assert_eq!(
                inspect_error,
                ArtifactCause::Io {
                    operation: "inspect artifact parent",
                    detail: Errno::BADF.to_string(),
                }
            );
            assert!(matches!(owner_error, ArtifactCause::WrongOwner { .. }));
        }

        fn retains_created_parent_transition_and_operation_failures() {
            let (drift_directory, drift_root) = root();
            let drift_artifact = target(&drift_root, "drift/leaf");
            let (mut drift_prepared, drift_opening) =
                created_opening(&drift_root, &drift_artifact, "drift");
            fs::set_permissions(drift_directory.path(), fs::Permissions::from_mode(0o755))
                .expect("the root authority must drift");
            let drift_error = drift_prepared
                .verify_and_pin_parent(drift_opening)
                .expect_err("authority drift before restriction must refuse");
            drop(drift_prepared);

            let (_restrict_directory, restrict_root) = root();
            let restrict_artifact = target(&restrict_root, "restrict/leaf");
            let (mut restrict_prepared, restrict_opening) =
                created_opening(&restrict_root, &restrict_artifact, "restrict");
            let restrict_error = restrict_prepared
                .verify_and_pin_parent_with_operations(
                    restrict_opening,
                    &mut |descriptor| fstat(descriptor),
                    &mut |_descriptor, _mode| Err(Errno::IO),
                    &mut |descriptor| fstat(descriptor),
                )
                .expect_err("an injected parent restriction failure must be retained");
            drop(restrict_prepared);

            let (_inspect_directory, inspect_root) = root();
            let inspect_artifact = target(&inspect_root, "inspect-after/leaf");
            let (mut inspect_prepared, inspect_opening) =
                created_opening(&inspect_root, &inspect_artifact, "inspect-after");
            let inspect_error = inspect_prepared
                .verify_and_pin_parent_with_operations(
                    inspect_opening,
                    &mut |descriptor| fstat(descriptor),
                    &mut |descriptor, mode| fchmod(descriptor, mode),
                    &mut |_descriptor| Err(Errno::BADF),
                )
                .expect_err("an injected parent reinspection failure must be retained");
            drop(inspect_prepared);

            assert!(matches!(drift_error, ArtifactCause::WrongMode { .. }));
            assert_eq!(
                restrict_error,
                ArtifactCause::Io {
                    operation: "restrict artifact parent",
                    detail: Errno::IO.to_string(),
                }
            );
            assert_eq!(
                inspect_error,
                ArtifactCause::Io {
                    operation: "reinspect artifact parent",
                    detail: Errno::BADF.to_string(),
                }
            );
        }

        fn refuses_changed_created_parent_proofs_and_poisoned_pinning() {
            let (_identity_directory, identity_root) = root();
            let identity_artifact = target(&identity_root, "identity/leaf");
            let (mut identity_prepared, identity_opening) =
                created_opening(&identity_root, &identity_artifact, "identity");
            let opened_identity_error = identity_prepared
                .verify_and_pin_parent_with_operations(
                    identity_opening,
                    &mut |descriptor| {
                        let mut stat = fstat(descriptor)?;
                        stat.st_ino = stat.st_ino.wrapping_add(1);
                        Ok(stat)
                    },
                    &mut |descriptor, mode| fchmod(descriptor, mode),
                    &mut |descriptor| fstat(descriptor),
                )
                .expect_err("a replaced created-parent descriptor must refuse");
            drop(identity_prepared);

            let (_mode_directory, mode_root) = root();
            let mode_artifact = target(&mode_root, "mode/leaf");
            let (mut mode_prepared, mode_opening) =
                created_opening(&mode_root, &mode_artifact, "mode");
            let mode_error = mode_prepared
                .verify_and_pin_parent_with_operations(
                    mode_opening,
                    &mut |descriptor| fstat(descriptor),
                    &mut |descriptor, mode| fchmod(descriptor, mode),
                    &mut |descriptor| {
                        let mut stat = fstat(descriptor)?;
                        stat.st_mode = (stat.st_mode & !0o777) | 0o755;
                        Ok(stat)
                    },
                )
                .expect_err("an invalid reinspected mode must refuse");
            drop(mode_prepared);

            let (_reinspection_directory, reinspection_root) = root();
            let reinspection_artifact = target(&reinspection_root, "reinspection/leaf");
            let (mut reinspection_prepared, reinspection_opening) =
                created_opening(&reinspection_root, &reinspection_artifact, "reinspection");
            let reinspected_identity_error = reinspection_prepared
                .verify_and_pin_parent_with_operations(
                    reinspection_opening,
                    &mut |descriptor| fstat(descriptor),
                    &mut |descriptor, mode| fchmod(descriptor, mode),
                    &mut |descriptor| {
                        let mut stat = fstat(descriptor)?;
                        stat.st_ino = stat.st_ino.wrapping_add(1);
                        Ok(stat)
                    },
                )
                .expect_err("a changed reinspected identity must refuse");
            drop(reinspection_prepared);

            let (_pin_directory, pin_root) = root();
            let pin_artifact = target(&pin_root, "pin/leaf");
            let (mut pin_prepared, pin_opening) = created_opening(&pin_root, &pin_artifact, "pin");
            let poisoned = catch_unwind(AssertUnwindSafe(|| {
                let _guard = pin_root
                    .ledger
                    .lock()
                    .expect("the ledger lock must begin healthy");
                panic!("poison the parent ledger");
            }));
            assert!(poisoned.is_err());
            let pin_error = pin_prepared
                .verify_and_pin_parent(pin_opening)
                .expect_err("a poisoned capability ledger must refuse pinning");
            drop(pin_prepared);

            assert!(matches!(
                opened_identity_error,
                ArtifactCause::IdentityChanged { .. }
            ));
            assert!(matches!(mode_error, ArtifactCause::WrongMode { .. }));
            assert!(matches!(
                reinspected_identity_error,
                ArtifactCause::IdentityChanged { .. }
            ));
            assert!(matches!(
                pin_error,
                ArtifactCause::Io {
                    operation: "lock artifact parent ledger",
                    ..
                }
            ));
        }

        fn retains_leaf_retention_and_initial_inspection_failures() {
            let (_retain_directory, retain_root) = root();
            let retain_artifact = target(&retain_root, "retain-leaf");
            let retain_error = retain_root
                .prepare_parent(&retain_artifact)
                .expect("the leaf parent must prepare")
                .create_leaf_with_operations(
                    &mut |_| {},
                    &mut |_| {},
                    &mut |_descriptor| Err(IoError::other("retain refused")),
                    &mut |descriptor| fstat(descriptor),
                    &mut |descriptor, mode| fchmod(descriptor, mode),
                    &mut |descriptor| fstat(descriptor),
                )
                .expect_err("an injected leaf rollback retention failure must be retained");

            let (inspect_directory, inspect_root) = root();
            let inspect_artifact = target(&inspect_root, "inspect-leaf");
            let inspect_error = inspect_root
                .prepare_parent(&inspect_artifact)
                .expect("the leaf parent must prepare")
                .create_leaf_with_operations(
                    &mut |_| {},
                    &mut |_| {},
                    &mut |descriptor| descriptor.try_clone_to_owned(),
                    &mut |_descriptor| Err(Errno::BADF),
                    &mut |descriptor, mode| fchmod(descriptor, mode),
                    &mut |descriptor| fstat(descriptor),
                )
                .expect_err("an injected initial leaf inspection failure must be retained");

            assert!(matches!(
                retain_error,
                ArtifactCause::Io {
                    operation: "retain artifact rollback parent",
                    ..
                }
            ));
            assert!(matches!(inspect_error, ArtifactCause::Rollback { .. }));
            assert!(inspect_directory.path().join("inspect-leaf").is_file());
        }

        fn retains_leaf_authority_and_restriction_failures() {
            let (drift_directory, drift_root) = root();
            let drift_artifact = target(&drift_root, "drift-leaf");
            let drift_error = drift_root
                .prepare_parent(&drift_artifact)
                .expect("the leaf parent must prepare")
                .create_leaf_with_operations(
                    &mut |_| {
                        fs::set_permissions(
                            drift_directory.path(),
                            fs::Permissions::from_mode(0o755),
                        )
                        .expect("the root authority must drift");
                    },
                    &mut |_| {},
                    &mut |descriptor| descriptor.try_clone_to_owned(),
                    &mut |descriptor| fstat(descriptor),
                    &mut |descriptor, mode| fchmod(descriptor, mode),
                    &mut |descriptor| fstat(descriptor),
                )
                .expect_err("authority drift after leaf creation must refuse");

            let (restrict_directory, restrict_root) = root();
            let restrict_artifact = target(&restrict_root, "restrict-leaf");
            let restrict_error = restrict_root
                .prepare_parent(&restrict_artifact)
                .expect("the leaf parent must prepare")
                .create_leaf_with_operations(
                    &mut |_| {},
                    &mut |_| {},
                    &mut |descriptor| descriptor.try_clone_to_owned(),
                    &mut |descriptor| fstat(descriptor),
                    &mut |_descriptor, _mode| Err(Errno::IO),
                    &mut |descriptor| fstat(descriptor),
                )
                .expect_err("an injected leaf restriction failure must be retained");

            assert!(matches!(drift_error, ArtifactCause::Rollback { .. }));
            assert_eq!(
                restrict_error,
                ArtifactCause::Io {
                    operation: "restrict artifact leaf",
                    detail: Errno::IO.to_string(),
                }
            );
            assert!(!restrict_directory.path().join("restrict-leaf").exists());
        }

        fn retains_leaf_reinspection_and_close_on_exec_failures() {
            let (inspect_directory, inspect_root) = root();
            let inspect_artifact = target(&inspect_root, "reinspect-leaf");
            let inspect_error = inspect_root
                .prepare_parent(&inspect_artifact)
                .expect("the leaf parent must prepare")
                .create_leaf_with_operations(
                    &mut |_| {},
                    &mut |_| {},
                    &mut |descriptor| descriptor.try_clone_to_owned(),
                    &mut |descriptor| fstat(descriptor),
                    &mut |descriptor, mode| fchmod(descriptor, mode),
                    &mut |_descriptor| Err(Errno::BADF),
                )
                .expect_err("an injected leaf reinspection failure must be retained");

            let (flags_directory, flags_root) = root();
            let flags_artifact = target(&flags_root, "flags-leaf");
            let flags_error = flags_root
                .prepare_parent(&flags_artifact)
                .expect("the leaf parent must prepare")
                .create_leaf_with_operations(
                    &mut |_| {},
                    &mut |_| {},
                    &mut |descriptor| descriptor.try_clone_to_owned(),
                    &mut |descriptor| fstat(descriptor),
                    &mut |descriptor, mode| {
                        fchmod(descriptor, mode)?;
                        fcntl_setfd(descriptor, FdFlags::empty())
                    },
                    &mut |descriptor| fstat(descriptor),
                )
                .expect_err("a leaf descriptor without close-on-exec must refuse");

            assert_eq!(
                inspect_error,
                ArtifactCause::Io {
                    operation: "reinspect artifact leaf",
                    detail: Errno::BADF.to_string(),
                }
            );
            assert_eq!(
                flags_error,
                ArtifactCause::MissingCloseOnExec {
                    path: flags_directory.path().join("flags-leaf")
                }
            );
            assert!(!inspect_directory.path().join("reinspect-leaf").exists());
            assert!(!flags_directory.path().join("flags-leaf").exists());
        }

        #[test]
        fn refuses_rollback_authority_drift_after_entry_inspection() {
            let (directory, root) = root();
            let artifact = target(&root, "leaf");
            fs::write(artifact.path(), b"leaf").expect("the rollback leaf must exist");
            fs::set_permissions(artifact.path(), fs::Permissions::from_mode(0o600))
                .expect("the rollback leaf must be owner-only");
            let identity = artifact_identity(
                &statat(&root.directory, "leaf", AtFlags::SYMLINK_NOFOLLOW)
                    .expect("the rollback leaf must inspect"),
            );
            let entry = CreatedArtifactEntry {
                parent: root.directory.try_clone().expect("the root must clone"),
                parent_identity: root.identity,
                parent_display: directory.path().to_path_buf(),
                name: "leaf".to_owned(),
                relative: PathBuf::from("leaf"),
                display: artifact.path().to_path_buf(),
                identity: Some(identity),
                directory: false,
            };
            let prepared = PreparedArtifactParent::new(
                &root,
                &artifact,
                root.setup
                    .lock()
                    .expect("the setup lock must remain healthy"),
            );
            let error = prepared
                .rollback_entry_with_transition(&entry, &mut || {
                    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                        .expect("the root authority must drift");
                })
                .expect_err("rollback authority drift after inspection must refuse");
            drop(prepared);

            assert_eq!(error.operation, "revalidate artifact rollback authority");
            assert!(artifact.path().is_file());
        }

        fn verifies_descriptor_and_leaf_identity_refusals() {
            let (directory, root) = root();
            let file_path = directory.path().join("leaf");
            fs::write(&file_path, b"leaf").expect("the leaf must exist");
            fs::set_permissions(&file_path, fs::Permissions::from_mode(0o600))
                .expect("the leaf must be owner-only");
            let descriptor = open(&file_path, OFlags::RDONLY, Mode::empty())
                .expect("the leaf descriptor must open");
            let stat = fstat(&descriptor).expect("the leaf descriptor must inspect");
            let directory_stat = fstat(&root.directory).expect("the root descriptor must inspect");

            let identity_error =
                verify_leaf(&file_path, &stat, different(artifact_identity(&stat)))
                    .expect_err("a different retained leaf identity must refuse");
            let type_error = verify_leaf(
                directory.path(),
                &directory_stat,
                artifact_identity(&directory_stat),
            )
            .expect_err("a directory cannot stand in for an artifact leaf");
            let root_identity_error = verify_directory_capability(
                &root.directory,
                different(root.identity),
                directory.path(),
            )
            .expect_err("a different retained root identity must refuse");
            fcntl_setfd(&descriptor, FdFlags::empty())
                .expect("the test descriptor flags must clear");
            let cloexec_error = verify_cloexec(&descriptor, &file_path)
                .expect_err("a descriptor without close-on-exec must refuse");

            assert!(matches!(
                identity_error,
                ArtifactCause::IdentityChanged { .. }
            ));
            assert!(matches!(type_error, ArtifactCause::WrongType { .. }));
            assert!(matches!(
                root_identity_error,
                ArtifactCause::IdentityChanged { .. }
            ));
            assert_eq!(
                cloexec_error,
                ArtifactCause::MissingCloseOnExec { path: file_path }
            );
        }

        fn refuses_non_directory_roots_and_invalid_leaf_metadata() {
            let (directory, _root) = root();
            let file_path = directory.path().join("leaf");
            fs::write(&file_path, b"leaf").expect("the leaf must exist");
            fs::set_permissions(&file_path, fs::Permissions::from_mode(0o600))
                .expect("the leaf must begin owner-only");
            let absolute_file = absolute(&file_path);
            let root_error = OwnedArtifactRoot::open(absolute_file)
                .expect_err("a regular file cannot serve as an artifact root");
            let descriptor = open(&file_path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
                .expect("the leaf descriptor must open");
            let stat = fstat(&descriptor).expect("the leaf descriptor must inspect");
            let identity = artifact_identity(&stat);
            let mut wrong_owner = stat;
            wrong_owner.st_uid = wrong_owner.st_uid.wrapping_add(1);
            let mut wrong_mode = stat;
            wrong_mode.st_mode = (wrong_mode.st_mode & !0o777) | 0o644;

            let directory_error = verify_directory(&file_path, &stat, 0o700)
                .expect_err("a file cannot satisfy the directory contract");
            let owner_error = verify_leaf(&file_path, &wrong_owner, identity)
                .expect_err("a foreign-owned leaf must refuse");
            let mode_error = verify_leaf(&file_path, &wrong_mode, identity)
                .expect_err("a broadly readable leaf must refuse");

            assert_eq!(
                root_error,
                ArtifactCause::NotDirectory {
                    path: file_path.clone()
                }
            );
            assert_eq!(
                directory_error,
                ArtifactCause::NotDirectory { path: file_path }
            );
            assert!(matches!(owner_error, ArtifactCause::WrongOwner { .. }));
            assert!(matches!(mode_error, ArtifactCause::WrongMode { .. }));
        }

        pub(in crate::process) fn assert_artifact_execution_boundary_refusals(rotation: usize) {
            let mut assertions: [fn(); 14] = [
                creates_one_owner_only_leaf_beneath_owner_only_parents,
                refuses_an_existing_leaf_without_changing_it,
                refuses_an_unledgered_existing_parent_without_changing_its_mode,
                refuses_prepared_parent_mode_drift_before_leaf_creation,
                rolls_back_setup_when_the_created_leaf_gains_an_extra_link,
                retains_injected_root_and_descriptor_inspection_failures,
                retains_parent_descriptor_verification_failures,
                retains_created_parent_transition_and_operation_failures,
                refuses_changed_created_parent_proofs_and_poisoned_pinning,
                retains_leaf_retention_and_initial_inspection_failures,
                retains_leaf_authority_and_restriction_failures,
                retains_leaf_reinspection_and_close_on_exec_failures,
                verifies_descriptor_and_leaf_identity_refusals,
                refuses_non_directory_roots_and_invalid_leaf_metadata,
            ];
            let assertion_count = assertions.len();
            assert!(rotation < assertion_count);
            assertions.rotate_left(rotation);
            for assertion in assertions {
                assertion();
            }
        }

        #[test]
        fn refuses_an_invalid_retained_parent_capability() {
            let (directory, root) = root();
            let relative = PathBuf::from("parent");
            let display = directory.path().join("parent");
            fs::create_dir_all(&display).expect("the retained parent must exist");
            fs::set_permissions(&display, fs::Permissions::from_mode(0o700))
                .expect("the retained parent must be owner-only");
            let descriptor = open(&display, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())
                .expect("the retained parent descriptor must open");
            fcntl_setfd(&descriptor, FdFlags::empty())
                .expect("the retained descriptor flags must clear");
            let identity = artifact_identity(
                &fstat(&descriptor).expect("the retained parent descriptor must inspect"),
            );
            root.ledger
                .lock()
                .expect("the parent ledger must lock")
                .insert(
                    relative.clone(),
                    ParentCapability {
                        directory: descriptor,
                        identity,
                    },
                );

            let error = root
                .pin_parent(&relative, &display, &root.directory, identity, false)
                .expect_err("an invalid retained parent capability must refuse");

            assert_eq!(error, ArtifactCause::MissingCloseOnExec { path: display });
        }

        #[test]
        fn refuses_authority_drift_inside_parent_creation() {
            let (directory, root) = root();
            let artifact = target(&root, "missing/leaf");
            let mut prepared = PreparedArtifactParent::new(
                &root,
                &artifact,
                root.setup
                    .lock()
                    .expect("the setup lock must remain healthy"),
            );
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("the root mode must drift");

            let error = prepared
                .open_or_create_parent("missing")
                .expect_err("root drift before parent creation must refuse");
            drop(prepared);

            assert!(matches!(error, ArtifactCause::WrongMode { .. }));
        }

        #[test]
        fn retains_a_created_parent_reopen_refusal() {
            let (directory, root) = root();
            let artifact = target(&root, "created/leaf");
            let mut prepared = PreparedArtifactParent::new(
                &root,
                &artifact,
                root.setup
                    .lock()
                    .expect("the setup lock must remain healthy"),
            );
            let error = prepared
                .open_or_create_parent_with_transition("created", &mut |created| {
                    fs::remove_dir(created).expect("the just-created parent must remove");
                    symlink("replacement", created)
                        .expect("the replacement symbolic link must exist");
                })
                .expect_err("a replaced created parent must refuse reopening");
            drop(prepared);

            assert_eq!(
                error,
                ArtifactCause::Symlink {
                    path: directory.path().join("created")
                }
            );
        }

        #[test]
        fn retains_typed_poisoned_lock_refusals() {
            let (_setup_directory, setup_root) = root();
            let setup_target = target(&setup_root, "leaf");
            let poisoned_setup = catch_unwind(AssertUnwindSafe(|| {
                let _guard = setup_root
                    .setup
                    .lock()
                    .expect("the setup lock must begin healthy");
                panic!("poison setup")
            }));
            assert!(poisoned_setup.is_err());
            let setup_error = setup_root
                .prepare_parent(&setup_target)
                .expect_err("the poisoned setup lock must refuse");

            let (ledger_directory, ledger_root) = root();
            let poisoned_ledger = catch_unwind(AssertUnwindSafe(|| {
                let _guard = ledger_root
                    .ledger
                    .lock()
                    .expect("the ledger lock must begin healthy");
                panic!("poison ledger")
            }));
            assert!(poisoned_ledger.is_err());
            let pin_error = ledger_root
                .pin_parent(
                    Path::new("parent"),
                    &ledger_directory.path().join("parent"),
                    &ledger_root.directory,
                    ledger_root.identity,
                    true,
                )
                .expect_err("the poisoned parent ledger must refuse pinning");
            let forget_error = ledger_root
                .forget_parent(Path::new("parent"), ledger_root.identity)
                .expect_err("the poisoned parent ledger must refuse forgetting");

            assert!(matches!(
                setup_error,
                ArtifactCause::Io {
                    operation: "lock artifact setup",
                    ..
                }
            ));
            assert!(matches!(
                pin_error,
                ArtifactCause::Io {
                    operation: "lock artifact parent ledger",
                    ..
                }
            ));
            assert!(forget_error.contains("poisoned"));
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "the rollback refusal witness constructs every recoverable state"
        )]
        fn retains_every_constructible_rollback_refusal() {
            let (directory, root) = root();
            let artifact = target(&root, "leaf");
            let prepared = PreparedArtifactParent::new(
                &root,
                &artifact,
                root.setup
                    .lock()
                    .expect("the setup lock must remain healthy"),
            );
            let display = directory.path().join("missing");
            let missing_identity = CreatedArtifactEntry {
                parent: root.directory.try_clone().expect("the root must clone"),
                parent_identity: root.identity,
                parent_display: directory.path().to_path_buf(),
                name: "missing".to_owned(),
                relative: PathBuf::from("missing"),
                display: display.clone(),
                identity: None,
                directory: false,
            };
            let missing_entry = CreatedArtifactEntry {
                parent: root.directory.try_clone().expect("the root must clone"),
                parent_identity: root.identity,
                parent_display: directory.path().to_path_buf(),
                name: "missing".to_owned(),
                relative: PathBuf::from("missing"),
                display: display.clone(),
                identity: Some(root.identity),
                directory: false,
            };
            let foreign_parent = CreatedArtifactEntry {
                parent: root.directory.try_clone().expect("the root must clone"),
                parent_identity: different(root.identity),
                parent_display: directory.path().to_path_buf(),
                name: "missing".to_owned(),
                relative: PathBuf::from("missing"),
                display,
                identity: Some(root.identity),
                directory: false,
            };

            let unidentified = prepared
                .rollback_entry(&missing_identity)
                .expect_err("an unidentified created entry must refuse rollback");
            let absent = prepared
                .rollback_entry(&missing_entry)
                .expect_err("an absent created entry must refuse rollback");
            let foreign = prepared
                .rollback_entry(&foreign_parent)
                .expect_err("a foreign rollback parent must refuse");

            let orphan_display = directory.path().join("orphan");
            fs::create_dir_all(&orphan_display).expect("the orphan directory must exist");
            fs::set_permissions(&orphan_display, fs::Permissions::from_mode(0o700))
                .expect("the orphan directory must be owner-only");
            let orphan_identity = artifact_identity(
                &statat(&root.directory, "orphan", AtFlags::SYMLINK_NOFOLLOW)
                    .expect("the orphan directory must inspect"),
            );
            let orphan = CreatedArtifactEntry {
                parent: root.directory.try_clone().expect("the root must clone"),
                parent_identity: root.identity,
                parent_display: directory.path().to_path_buf(),
                name: "orphan".to_owned(),
                relative: PathBuf::from("orphan"),
                display: orphan_display,
                identity: Some(orphan_identity),
                directory: true,
            };
            let forget = prepared
                .rollback_entry(&orphan)
                .expect_err("an unledgered removed parent must refuse forgetting");

            let directory_as_leaf_display = directory.path().join("directory-as-leaf");
            fs::create_dir_all(&directory_as_leaf_display)
                .expect("the directory-shaped leaf must exist");
            fs::set_permissions(
                &directory_as_leaf_display,
                fs::Permissions::from_mode(0o700),
            )
            .expect("the directory-shaped leaf must be owner-only");
            let directory_as_leaf_identity = artifact_identity(
                &statat(
                    &root.directory,
                    "directory-as-leaf",
                    AtFlags::SYMLINK_NOFOLLOW,
                )
                .expect("the directory-shaped leaf must inspect"),
            );
            let directory_as_leaf = CreatedArtifactEntry {
                parent: root.directory.try_clone().expect("the root must clone"),
                parent_identity: root.identity,
                parent_display: directory.path().to_path_buf(),
                name: "directory-as-leaf".to_owned(),
                relative: PathBuf::from("directory-as-leaf"),
                display: directory_as_leaf_display,
                identity: Some(directory_as_leaf_identity),
                directory: false,
            };
            let unlink = prepared
                .rollback_entry(&directory_as_leaf)
                .expect_err("leaf removal flags must not remove a directory");
            drop(prepared);

            assert_eq!(unidentified.operation, "identify created artifact entry");
            assert_eq!(absent.operation, "inspect created artifact entry");
            assert_eq!(foreign.operation, "revalidate artifact rollback authority");
            assert_eq!(forget.operation, "forget removed artifact parent");
            assert_eq!(unlink.operation, "remove created artifact leaf");

            let first = ArtifactRollbackRefusal {
                operation: "first",
                path: PathBuf::from("first"),
                detail: "first".to_owned(),
            };
            let second = ArtifactRollbackRefusal {
                operation: "second",
                path: PathBuf::from("second"),
                detail: "second".to_owned(),
            };
            let mut refusals = None;
            push_rollback_refusal(&mut refusals, first.clone());
            push_rollback_refusal(&mut refusals, second.clone());
            let found = refusals.expect("the refusal sequence must be non-empty");

            assert_eq!(found.head, first);
            assert_eq!(found.tail, vec![second]);
        }
    }

    #[cfg(not(unix))]
    mod artifact_creation {
        use crate::model::repository::AbsolutePath;
        use crate::process::{ArtifactCause, OwnedArtifactRoot, OwnedRootIdentity};

        #[test]
        fn refuses_without_unix_descriptor_confinement() {
            let path = AbsolutePath::parse("/owned").expect("the owned root must parse");

            let error =
                OwnedArtifactRoot::open(path).expect_err("a non-Unix platform must fail closed");

            assert_eq!(
                error,
                ArtifactCause::UnsupportedPlatform {
                    operation: "open artifact root"
                }
            );
        }

        #[test]
        fn refuses_configured_child_creation_without_unix_confinement() {
            let path = AbsolutePath::parse("/owned").expect("the owned root must parse");
            let capability = OwnedRootIdentity::capture(path)
                .expect("the portable root marker must remain constructible");

            let error = capability
                .create_artifact_executor()
                .expect_err("configured creation must fail closed off Unix");

            assert_eq!(
                error,
                ArtifactCause::UnsupportedPlatform {
                    operation: "create configured artifact root"
                }
            );
        }
    }

    #[cfg(unix)]
    mod artifact_contract {
        use super::request;
        use crate::failure::FailureClass;
        use crate::model::repository::{AbsolutePath, RepositoryPath};
        use crate::model::task::Observation;
        use crate::process::{
            ArtifactCause, ArtifactExecutor, ArtifactFailure, ArtifactRequest, ArtifactResult,
            CancellableChildExecution, Cancellation, ChildResult, CompleteArtifact, Completion,
            Error, Executor, GeneratedArtifactFailure, OwnedArtifactRoot, PartialArtifact,
            ProcessArtifactExecutor, default_execute_cancellable,
        };
        use core::cell::RefCell;
        use core::error::Error as _;
        use core::num::NonZeroU64;
        use core::slice::from_ref;
        use std::fs::{self, File};
        use std::io::Read as _;
        use std::os::unix::fs::PermissionsExt as _;
        use tempfile::{tempdir, tempfile};

        #[derive(Debug)]
        struct ArtifactFake {
            ordinary_requests: RefCell<Vec<super::super::ChildRequest>>,
            requests: RefCell<Vec<ArtifactRequest>>,
            child: ChildResult,
            result: RefCell<Option<ArtifactResult>>,
        }

        impl ArtifactFake {
            fn take_result(&self) -> ArtifactResult {
                self.result
                    .borrow_mut()
                    .take()
                    .expect("the artifact result must be consumed once")
            }
        }

        impl Executor for ArtifactFake {
            fn execute(&self, request: &super::super::ChildRequest) -> Result<ChildResult, Error> {
                self.ordinary_requests.borrow_mut().push(request.clone());
                Ok(self.child.clone())
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &super::super::ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, Error> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        impl ArtifactExecutor for ArtifactFake {
            fn execute_artifact(&self, request: &ArtifactRequest) -> Result<ArtifactResult, Error> {
                self.requests.borrow_mut().push(request.clone());
                Ok(self.take_result())
            }
        }

        fn execute_both(
            executor: &impl ArtifactExecutor,
            request: &ArtifactRequest,
        ) -> Result<(ChildResult, ArtifactResult), Error> {
            Ok((
                executor.execute(request.child())?,
                executor.execute_artifact(request)?,
            ))
        }

        #[test]
        fn binds_complete_output_to_one_artifact_execution() {
            let directory = tempdir().expect("the owned root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root must be owner-only");
            let root = AbsolutePath::parse(
                directory
                    .path()
                    .to_str()
                    .expect("the owned root path must be UTF-8"),
            )
            .expect("the owned root must parse");
            let authority =
                OwnedArtifactRoot::open(root.clone()).expect("the owned root descriptor must open");
            let relative = RepositoryPath::parse("lists/global.json")
                .expect("the relative artifact path must parse");
            let path = authority.bind(relative.clone());
            let expected_path = directory.path().join("lists/global.json");
            let request = ArtifactRequest::new(
                request("cargo", &["mutants", "--list", "--json"]),
                path.clone(),
                NonZeroU64::new(16 * 1024 * 1024).expect("the limit is non-zero"),
            );
            let child = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            };
            let reader = tempfile().expect("the retained reader must open");
            reader
                .set_len(7)
                .expect("the retained reader must contain seven bytes");
            let executor = ArtifactFake {
                ordinary_requests: RefCell::new(Vec::new()),
                requests: RefCell::new(Vec::new()),
                child: child.clone(),
                result: RefCell::new(Some(ArtifactResult::new(
                    child.clone(),
                    CompleteArtifact::new(path, 7, reader),
                ))),
            };

            let (ordinary, result) = execute_both(&executor, &request)
                .expect("the fake child must support both execution contracts");

            assert_eq!(request.child().rendered(), "cargo mutants --list --json");
            assert_eq!(request.stdout().root(), &root);
            assert_eq!(request.stdout().relative(), &relative);
            assert_eq!(request.stdout().path(), expected_path);
            assert_eq!(request.limit().get(), 16 * 1024 * 1024);
            assert_eq!(ordinary, child);
            assert_eq!(result.child(), &child);
            assert_eq!(result.stdout().path(), expected_path);
            assert_eq!(result.stdout().total_bytes(), 7);
            assert_eq!(
                result
                    .stdout()
                    .reader()
                    .metadata()
                    .expect("the retained reader must remain open")
                    .len(),
                7
            );
            assert_eq!(
                executor.ordinary_requests.borrow().as_slice(),
                from_ref(request.child())
            );
            assert_eq!(executor.requests.borrow().as_slice(), from_ref(&request));
            assert!(executor.result.borrow().is_none());
        }

        #[test]
        #[expect(
            clippy::verbose_file_reads,
            reason = "the test must read through the retained handle after path replacement"
        )]
        fn retains_the_open_artifact_when_its_path_is_replaced() {
            let owned = tempdir().expect("the owned root must build");
            fs::set_permissions(owned.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root must be owner-only");
            let root =
                AbsolutePath::parse(owned.path().to_str().expect("the owned root must be UTF-8"))
                    .expect("the owned root must parse");
            let authority =
                OwnedArtifactRoot::open(root).expect("the owned root descriptor must open");
            let relative = RepositoryPath::parse("result.json")
                .expect("the relative artifact path must parse");
            let path = authority.bind(relative);
            fs::write(path.path(), b"original").expect("the original artifact must exist");
            let reader = File::open(path.path()).expect("the original artifact must open");
            let artifact = CompleteArtifact::new(path, 8, reader);
            fs::remove_file(artifact.path()).expect("the original path must unlink");
            fs::write(artifact.path(), b"replacement")
                .expect("the replacement artifact must exist");
            let mut retained = artifact.reader();
            let mut bytes = Vec::new();

            retained
                .read_to_end(&mut bytes)
                .expect("the retained artifact must remain readable");

            assert_eq!(bytes, b"original");
            assert_eq!(
                fs::read(artifact.path()).expect("the replacement must be readable"),
                b"replacement"
            );
        }

        #[test]
        fn binds_a_post_spawn_refusal_to_complete_reaped_evidence() {
            let (directory, path) = super::owned_path("list.json");
            let request = ArtifactRequest::new(
                request("cargo", &["mutants", "--list", "--json"]),
                path.clone(),
                NonZeroU64::new(16).expect("the limit is non-zero"),
            );
            let child = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            };

            let failure = ArtifactFailure::new(
                request.clone(),
                ArtifactCause::Limit {
                    limit: 16,
                    observed: Some(17),
                },
                child.clone(),
                PartialArtifact::new(path, 9),
            );

            assert_eq!(failure.request(), &request);
            assert_eq!(failure.child(), &child);
            assert_eq!(failure.partial().path(), directory.path().join("list.json"));
            assert_eq!(failure.partial().total_bytes(), 9);
            assert_eq!(
                failure.cause(),
                &ArtifactCause::Limit {
                    limit: 16,
                    observed: Some(17),
                }
            );
        }

        #[test]
        fn binds_generated_output_to_one_root_and_reaped_failure() {
            let directory = tempdir().expect("the owned root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root must be owner-only");
            let root = AbsolutePath::parse(
                directory
                    .path()
                    .to_str()
                    .expect("the owned root path must be UTF-8"),
            )
            .expect("the owned root must parse");
            let first = ProcessArtifactExecutor::new(
                root.clone(),
                NonZeroU64::new(64).expect("the aggregate limit is non-zero"),
            )
            .expect("the first executor must open the owned root");
            let second = ProcessArtifactExecutor::new(
                root,
                NonZeroU64::new(64).expect("the aggregate limit is non-zero"),
            )
            .expect("the second executor must open the same physical root");
            let child = request("cargo", &["mutants"]);
            let relative = RepositoryPath::parse("tasks/outcomes.json")
                .expect("the generated path must parse");
            let limit = NonZeroU64::new(32).expect("the local limit is non-zero");
            let generated = first.generated_request(child.clone(), relative.clone(), limit);
            let same_root = first.request(child.clone(), relative.clone(), limit);
            let foreign = second.generated_request(child, relative.clone(), limit);
            let reaped = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            };
            let failure = GeneratedArtifactFailure {
                request: generated.clone(),
                cause: ArtifactCause::Limit {
                    limit: 32,
                    observed: Some(33),
                },
                child: reaped.clone(),
            };
            let error = Error::GeneratedArtifact {
                failure: Box::new(failure.clone()),
            };

            assert_eq!(generated.child().rendered(), "cargo mutants");
            assert_eq!(generated.output(), same_root.stdout());
            assert_eq!(generated.output().relative(), &relative);
            assert_eq!(generated.limit(), limit);
            assert_ne!(generated.output(), foreign.output());
            assert_eq!(failure.request(), &generated);
            assert_eq!(
                failure.cause(),
                &ArtifactCause::Limit {
                    limit: 32,
                    observed: Some(33)
                }
            );
            assert_eq!(failure.child(), &reaped);
            assert_eq!(error.class(), FailureClass::Tooling);
            assert_eq!(
                error.to_string(),
                format!(
                    "cargo mutants left an invalid generated artifact at {}: artifact limit 32 was exceeded at 33",
                    generated.output().path().display()
                )
            );
            assert!(error.source().is_none());
        }

        #[test]
        fn refuses_paths_that_can_escape_or_alias_the_owned_root() {
            let paths = ["", "/list.json", "../list.json", "./list.json"];

            let results = paths.map(RepositoryPath::parse);

            assert!(results.iter().all(Result::is_err));
        }
    }

    #[cfg(unix)]
    mod process_artifact_executor {
        #[cfg(unix)]
        pub(super) mod write_input {
            use crate::model::repository::{AbsolutePath, RepositoryPath};
            use crate::process::{ArtifactCause, ProcessArtifactExecutor};
            use core::num::NonZeroU64;
            use rustix::io::Errno;
            use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
            use std::env;
            use std::fs;
            use std::io;
            use std::os::unix::fs::PermissionsExt as _;
            use std::process::Command;

            fn executor(limit: u64) -> (tempfile::TempDir, ProcessArtifactExecutor) {
                let directory = tempfile::tempdir().expect("the owned root must exist");
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the owned root must be owner-only");
                let root = AbsolutePath::parse(
                    directory
                        .path()
                        .to_str()
                        .expect("the owned root path must be UTF-8"),
                )
                .expect("the owned root must parse");
                let executor = ProcessArtifactExecutor::new(
                    root,
                    NonZeroU64::new(limit).expect("the aggregate limit must be non-zero"),
                )
                .expect("the artifact executor must open");
                (directory, executor)
            }

            #[test]
            fn writes_one_charged_owner_only_input_at_the_exact_bound_path() {
                let (directory, executor) = executor(16);
                let relative = RepositoryPath::parse("projection.diff")
                    .expect("the projection path must parse");
                let limit = NonZeroU64::new(16).expect("the input limit must be non-zero");
                let expected = executor.root.bind(relative);

                let path = executor.write_input(expected.relative().clone(), b"projection", limit);

                assert_eq!(path, Ok(expected));
                assert_eq!(
                    fs::read(directory.path().join("projection.diff"))
                        .expect("the input must be readable"),
                    b"projection"
                );
                assert_eq!(
                    fs::metadata(directory.path().join("projection.diff"))
                        .expect("the input metadata must remain readable")
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
                assert_eq!(executor.used_bytes(), 10);
            }

            #[test]
            fn refuses_an_existing_input_without_charge() {
                let (directory, executor) = executor(16);
                let relative = RepositoryPath::parse("projection.diff")
                    .expect("the projection path must parse");
                fs::write(directory.path().join("projection.diff"), b"existing")
                    .expect("the pre-existing input must be created");

                let refusal = executor.write_input(
                    relative,
                    b"replacement",
                    NonZeroU64::new(16).expect("the input limit must be non-zero"),
                );

                assert_eq!(
                    refusal,
                    Err(ArtifactCause::Existing {
                        path: directory.path().join("projection.diff"),
                    })
                );
                assert_eq!(executor.used_bytes(), 0);
                assert_eq!(
                    fs::read(directory.path().join("projection.diff"))
                        .expect("the pre-existing input must remain readable"),
                    b"existing"
                );
            }

            #[test]
            fn accepts_the_empty_input() {
                let relative =
                    RepositoryPath::parse("empty.diff").expect("the empty path must parse");
                let (directory, executor) = executor(8);
                let expected = executor.root.bind(relative.clone());

                let result = executor.write_input(
                    relative,
                    b"",
                    NonZeroU64::new(8).expect("the limit must exist"),
                );

                assert_eq!(result, Ok(expected));
                assert_eq!(
                    fs::read(directory.path().join("empty.diff")).expect("the empty input"),
                    b""
                );
                assert_eq!(executor.used_bytes(), 0);
                assert!(directory.path().join("empty.diff").is_file());
            }

            #[test]
            fn accepts_one_byte_at_both_minimum_allowances() {
                let (directory, executor) = executor(1);
                let relative =
                    RepositoryPath::parse("minimum.diff").expect("the minimum path must parse");
                let expected = executor.root.bind(relative.clone());

                let result = executor.write_input(relative, b"x", NonZeroU64::MIN);

                assert_eq!(result, Ok(expected));
                assert_eq!(
                    fs::read(directory.path().join("minimum.diff")).expect("input"),
                    b"x"
                );
                assert_eq!(executor.used_bytes(), 1);
            }

            #[test]
            fn writes_every_chunk_and_the_last_byte_at_both_limits() {
                let size = usize::from(u16::MAX)
                    .checked_add(1)
                    .expect("two chunks fit");
                let total = u64::try_from(size).expect("the input size must fit");
                let (directory, executor) = executor(total);
                let relative =
                    RepositoryPath::parse("chunks.diff").expect("the chunk path must parse");
                let expected = executor.root.bind(relative.clone());
                let mut input = vec![b'x'; usize::from(u16::MAX)];
                input.push(b'y');
                let limit = NonZeroU64::new(total).expect("the input is not empty");

                let result = executor.write_input(relative, &input, limit);

                assert_eq!(result, Ok(expected));
                assert_eq!(
                    fs::read(directory.path().join("chunks.diff")).expect("input"),
                    input
                );
                assert_eq!(executor.used_bytes(), total);
            }

            #[test]
            fn accepts_an_input_at_its_exact_local_limit() {
                let relative =
                    RepositoryPath::parse("local.diff").expect("the local path must parse");
                let (directory, executor) = executor(8);
                let expected = executor.root.bind(relative.clone());

                let result = executor.write_input(
                    relative,
                    b"1234",
                    NonZeroU64::new(4).expect("the limit must exist"),
                );

                assert_eq!(result, Ok(expected));
                assert_eq!(
                    fs::read(directory.path().join("local.diff")).expect("the local input"),
                    b"1234"
                );
                assert_eq!(executor.used_bytes(), 4);
            }

            #[test]
            fn accepts_an_input_at_its_exact_aggregate_limit() {
                let relative =
                    RepositoryPath::parse("aggregate.diff").expect("the aggregate path must parse");
                let (directory, executor) = executor(4);
                let expected = executor.root.bind(relative.clone());

                let result = executor.write_input(
                    relative,
                    b"1234",
                    NonZeroU64::new(8).expect("the limit must exist"),
                );

                assert_eq!(result, Ok(expected));
                assert_eq!(
                    fs::read(directory.path().join("aggregate.diff")).expect("the aggregate input"),
                    b"1234"
                );
                assert_eq!(executor.used_bytes(), 4);
            }

            #[test]
            fn refuses_a_local_limit_crossing_before_file_creation() {
                let relative = RepositoryPath::parse("projection.diff")
                    .expect("the projection path must parse");
                let (directory, executor) = executor(16);

                let refusal = executor.write_input(relative, b"12", NonZeroU64::MIN);

                assert_eq!(
                    refusal,
                    Err(ArtifactCause::Limit {
                        limit: 1,
                        observed: Some(2),
                    })
                );
                assert_eq!(executor.used_bytes(), 0);
                assert!(!directory.path().join("projection.diff").exists());
            }

            #[test]
            fn refuses_an_aggregate_limit_crossing_before_file_creation() {
                let relative = RepositoryPath::parse("projection.diff")
                    .expect("the projection path must parse");
                let (directory, executor) = executor(1);

                let refusal = executor.write_input(
                    relative,
                    b"12",
                    NonZeroU64::new(16).expect("the local limit must be non-zero"),
                );

                assert_eq!(
                    refusal,
                    Err(ArtifactCause::AggregateLimit {
                        limit: 1,
                        observed: Some(2),
                    })
                );
                assert_eq!(executor.used_bytes(), 0);
                assert!(!directory.path().join("projection.diff").exists());
            }

            #[test]
            fn retains_only_descriptor_accepted_bytes_after_a_write_refusal() {
                const CHILD: &str = "RTI_WRITE_INPUT_FILE_LIMIT_CHILD";
                if env::var_os(CHILD).is_some() {
                    let original = getrlimit(Resource::Fsize);
                    setrlimit(
                        Resource::Fsize,
                        Rlimit {
                            current: Some(512),
                            maximum: original.maximum,
                        },
                    )
                    .expect("the child file-size limit must narrow");
                    let (directory, executor) = executor(1_024);
                    let relative = RepositoryPath::parse("projection.diff")
                        .expect("the projection path must parse");
                    let input = vec![b'x'; 1_024];

                    let refusal = executor.write_input(
                        relative,
                        &input,
                        NonZeroU64::new(1_024).expect("the input limit must be non-zero"),
                    );

                    setrlimit(Resource::Fsize, original)
                        .expect("the child file-size limit must restore");
                    assert_eq!(
                        refusal,
                        Err(ArtifactCause::Io {
                            operation: "write",
                            detail: io::Error::from_raw_os_error(Errno::FBIG.raw_os_error())
                                .to_string(),
                        })
                    );
                    assert_eq!(executor.used_bytes(), 512);
                    assert_eq!(
                        fs::read(directory.path().join("projection.diff"))
                            .expect("the partial input must remain observable"),
                        vec![b'x'; 512]
                    );
                    return;
                }
                let test_name = concat!(
                    module_path!(),
                    "::retains_only_descriptor_accepted_bytes_after_a_write_refusal"
                )
                .strip_prefix("rust_test_isolator::")
                .expect("the library test path must carry its crate prefix");

                let output = Command::new("sh")
                    .args(["-c", "trap '' XFSZ; exec \"$@\"", "sh"])
                    .arg(env::current_exe().expect("the current test binary must resolve"))
                    .args(["--exact", test_name, "--nocapture"])
                    .env(CHILD, "1")
                    .output()
                    .expect("the file-limited test child must run");

                let success: i32 = 0;
                assert_eq!(output.status.code(), Some(success), "{output:?}");
                assert_eq!(output.stderr, b"");
            }
        }

        mod child_parent_generated_request {
            use super::super::request;
            use crate::model::repository::{AbsolutePath, RepositoryPath};
            use crate::process::{GeneratedParent, ProcessArtifactExecutor};
            use core::cell::RefCell;
            use core::num::NonZeroU64;
            use std::fs;
            use std::os::unix::fs::PermissionsExt as _;

            #[test]
            fn binds_the_exact_output_before_building_its_child() {
                let directory = tempfile::tempdir().expect("the owned root must exist");
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the owned root must be owner-only");
                let root = AbsolutePath::parse(
                    directory
                        .path()
                        .to_str()
                        .expect("the owned root path must be UTF-8"),
                )
                .expect("the owned root must parse");
                let executor = ProcessArtifactExecutor::new(
                    root,
                    NonZeroU64::new(64).expect("the aggregate limit must be non-zero"),
                )
                .expect("the artifact executor must open");
                let relative = RepositoryPath::parse("parent/outcomes.json")
                    .expect("the generated path must parse");
                let observed = RefCell::new(None);

                let generated = executor.child_parent_generated_request(
                    relative.clone(),
                    NonZeroU64::new(32).expect("the local limit must be non-zero"),
                    |output| {
                        observed.replace(Some(output.clone()));
                        request("cargo", &["mutants"])
                    },
                );

                let observed_output = observed.into_inner();
                assert_eq!(observed_output.as_ref(), Some(generated.output()));
                assert_eq!(generated.output().relative(), &relative);
                assert_eq!(generated.limit().get(), 32);
                assert_eq!(generated.child().rendered(), "cargo mutants");
                assert_eq!(generated.parent, GeneratedParent::ChildCreated);
            }
        }

        mod new {
            use crate::model::repository::AbsolutePath;
            use crate::process::{ArtifactCause, Errno, ProcessArtifactExecutor};
            use core::num::NonZeroU64;
            use std::fs;
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            use std::path::Path;

            #[test]
            fn classifies_every_root_shape() {
                let parent = tempfile::tempdir().expect("the fixture parent must exist");
                let missing = parent.path().join("missing");
                let file = parent.path().join("file");
                fs::File::create(&file).expect("the file root must exist");
                let wide = parent.path().join("wide");
                fs::create_dir_all(&wide).expect("the wide root must exist");
                fs::set_permissions(&wide, fs::Permissions::from_mode(0o755))
                    .expect("the wide root mode must be set");
                let linked = parent.path().join("linked");
                symlink(&wide, &linked).expect("the linked root must exist");
                let owned = parent.path().join("owned");
                fs::create_dir_all(&owned).expect("the owned root must exist");
                fs::set_permissions(&owned, fs::Permissions::from_mode(0o700))
                    .expect("the owned root mode must be set");
                let limit = NonZeroU64::new(64).expect("the limit must be non-zero");
                let absolute = |path: &Path| {
                    AbsolutePath::parse(path.to_str().expect("the root path must be UTF-8"))
                        .expect("the root path must be absolute")
                };

                let [
                    missing_result,
                    file_result,
                    wide_result,
                    linked_result,
                    owned_result,
                ] = [&missing, &file, &wide, &linked, &owned]
                    .map(|path| ProcessArtifactExecutor::new(absolute(path), limit).map(|_| ()));

                assert_eq!(
                    missing_result,
                    Err(ArtifactCause::Io {
                        operation: "open artifact root",
                        detail: Errno::NOENT.to_string(),
                    })
                );
                assert_eq!(file_result, Err(ArtifactCause::NotDirectory { path: file }));
                assert_eq!(
                    wide_result,
                    Err(ArtifactCause::WrongMode {
                        path: wide,
                        expected: 0o700,
                        actual: 0o755,
                    })
                );
                assert_eq!(linked_result, Err(ArtifactCause::Symlink { path: linked }));
                assert_eq!(owned_result, Ok(()));
            }
        }

        mod execute_generated {
            use crate::model::repository::{AbsolutePath, RepositoryPath};
            use crate::process::{
                ArtifactCause, ChildRequest, Error, OwnedRootIdentity, ProcessArtifactExecutor,
                StdoutCapture, tests::generated_artifact_execution,
            };
            use core::num::NonZeroU64;
            use std::fs;
            use std::os::unix::fs::PermissionsExt as _;
            use std::path::PathBuf;

            #[test]
            fn preserves_every_generated_artifact_boundary_refusal() {
                generated_artifact_execution::assert_generated_artifact_boundary_refusals(0);
            }

            #[test]
            fn executes_one_leaf_below_a_child_created_parent() {
                let directory = tempfile::tempdir().expect("the invocation root must exist");
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the invocation root must be owner-only");
                let root = AbsolutePath::parse(
                    directory
                        .path()
                        .to_str()
                        .expect("the invocation root path must be UTF-8"),
                )
                .expect("the invocation root must be absolute");
                let capability = OwnedRootIdentity::capture(root)
                    .expect("the invocation root capability must open");
                let configured = capability
                    .create_artifact_executor()
                    .expect("the configured artifact root must open");
                let child_root = configured.root.path;
                let child_directory = child_root.to_string().into();
                let output = RepositoryPath::parse("prepared/generated/outcomes.json")
                    .expect("the generated path must parse");
                let limit = NonZeroU64::new(128).expect("the artifact limit must be non-zero");
                let executor = ProcessArtifactExecutor::new(child_root, limit)
                    .expect("the configured artifact root must reopen");
                let generated = executor.child_parent_generated_request(output, limit, |_output| {
                    ChildRequest {
                        program: "sh".to_owned(),
                        arguments: vec![
                            "-c".to_owned(),
                            "mkdir -m 700 prepared/generated; umask 077; printf data > \
                                 prepared/generated/outcomes.json"
                                .to_owned(),
                        ],
                        directory: child_directory,
                        environment: Vec::new(),
                        stdout_capture: StdoutCapture::Diagnostic,
                    }
                });

                let outcome = executor.execute_generated(generated);

                let result = outcome.expect("the child-created parent must reopen");

                assert_eq!(result.artifact().total_bytes(), 4);
                assert_eq!(
                    result.request().output().relative().to_string(),
                    "prepared/generated/outcomes.json"
                );
            }

            #[test]
            fn refuses_an_existing_delegated_parent() {
                let directory = tempfile::tempdir().expect("the invocation root must exist");
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the invocation root must be owner-only");
                let root = AbsolutePath::parse(
                    directory
                        .path()
                        .to_str()
                        .expect("the invocation root path must be UTF-8"),
                )
                .expect("the invocation root must be absolute");
                let capability = OwnedRootIdentity::capture(root)
                    .expect("the invocation root capability must open");
                let configured = capability
                    .create_artifact_executor()
                    .expect("the configured artifact root must open");
                let child_root = configured.root.path;
                let child_directory = PathBuf::from(child_root.to_string());
                let output = RepositoryPath::parse("prepared/generated/outcomes.json")
                    .expect("the generated path must parse");
                let limit = NonZeroU64::new(128).expect("the artifact limit must be non-zero");
                let executor = ProcessArtifactExecutor::new(child_root, limit)
                    .expect("the configured artifact root must reopen");
                let seed = executor.root.bind(
                    RepositoryPath::parse("prepared/seed").expect("the seed path must parse"),
                );
                drop(
                    executor
                        .root
                        .create_new(&seed)
                        .expect("the prepared prefix must be invocation-owned"),
                );
                fs::create_dir_all(child_directory.join("prepared/generated"))
                    .expect("the conflicting delegated parent must exist");
                fs::set_permissions(
                    child_directory.join("prepared/generated"),
                    fs::Permissions::from_mode(0o700),
                )
                .expect("the conflicting delegated parent must be owner-only");
                let generated = executor.child_parent_generated_request(output, limit, |_output| {
                    ChildRequest {
                        program: "true".to_owned(),
                        arguments: Vec::new(),
                        directory: child_directory,
                        environment: Vec::new(),
                        stdout_capture: StdoutCapture::Diagnostic,
                    }
                });

                let outcome = executor.execute_generated(generated);

                let error = outcome.expect_err("the existing delegated parent must refuse");

                let Error::GeneratedArtifactSetup { cause, .. } = error else {
                    panic!("unexpected generated artifact refusal: {error}");
                };
                assert!(matches!(cause, ArtifactCause::Existing { .. }));
            }

            #[test]
            fn creates_one_missing_parent_before_starting_the_child() {
                let directory = tempfile::tempdir().expect("the invocation root must exist");
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the invocation root must be owner-only");
                let root = AbsolutePath::parse(
                    directory
                        .path()
                        .to_str()
                        .expect("the invocation root path must be UTF-8"),
                )
                .expect("the invocation root must be absolute");
                let executor = ProcessArtifactExecutor::new(
                    root,
                    NonZeroU64::new(128).expect("the artifact limit must be non-zero"),
                )
                .expect("the artifact root must open");
                let child = ChildRequest {
                    program: "sh".to_owned(),
                    arguments: vec![
                        "-c".to_owned(),
                        "umask 077; printf data > generated/outcomes.json".to_owned(),
                    ],
                    directory: directory.path().to_path_buf(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                };
                let generated = executor.generated_request(
                    child,
                    RepositoryPath::parse("generated/outcomes.json")
                        .expect("the generated path must parse"),
                    NonZeroU64::new(128).expect("the artifact limit must be non-zero"),
                );

                let outcome = executor.execute_generated(generated);

                let result = outcome.expect("the missing parent must be created before spawn");

                assert_eq!(result.artifact().total_bytes(), 4);
                assert!(directory.path().join("generated").is_dir());
            }

            #[test]
            fn reuses_one_parent_owned_by_an_earlier_execution() {
                let directory = tempfile::tempdir().expect("the invocation root must exist");
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the invocation root must be owner-only");
                let root = AbsolutePath::parse(
                    directory
                        .path()
                        .to_str()
                        .expect("the invocation root path must be UTF-8"),
                )
                .expect("the invocation root must be absolute");
                let limit = NonZeroU64::new(128).expect("the artifact limit must be non-zero");
                let executor =
                    ProcessArtifactExecutor::new(root, limit).expect("the artifact root must open");
                let child = |name: &str| ChildRequest {
                    program: "sh".to_owned(),
                    arguments: vec![
                        "-c".to_owned(),
                        format!("umask 077; printf data > generated/{name}"),
                    ],
                    directory: directory.path().to_path_buf(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                };
                let first = executor.generated_request(
                    child("first.json"),
                    RepositoryPath::parse("generated/first.json")
                        .expect("the first generated path must parse"),
                    limit,
                );
                executor
                    .execute_generated(first)
                    .expect("the first execution must own its parent");
                let second = executor.generated_request(
                    child("second.json"),
                    RepositoryPath::parse("generated/second.json")
                        .expect("the second generated path must parse"),
                    limit,
                );

                let outcome = executor.execute_generated(second);

                let result = outcome.expect("the owned parent must reopen");

                assert_eq!(result.artifact().total_bytes(), 4);
                assert!(directory.path().join("generated/first.json").is_file());
                assert!(directory.path().join("generated/second.json").is_file());
            }

            #[test]
            fn refuses_a_non_directory_parent_before_starting_the_child() {
                let directory = tempfile::tempdir().expect("the invocation root must exist");
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the invocation root must be owner-only");
                fs::write(directory.path().join("blocked"), b"not a directory")
                    .expect("the blocking file must exist");
                let root = AbsolutePath::parse(
                    directory
                        .path()
                        .to_str()
                        .expect("the invocation root path must be UTF-8"),
                )
                .expect("the invocation root must be absolute");
                let limit = NonZeroU64::new(128).expect("the artifact limit must be non-zero");
                let executor =
                    ProcessArtifactExecutor::new(root, limit).expect("the artifact root must open");
                let generated = executor.generated_request(
                    ChildRequest {
                        program: "true".to_owned(),
                        arguments: Vec::new(),
                        directory: directory.path().to_path_buf(),
                        environment: Vec::new(),
                        stdout_capture: StdoutCapture::Diagnostic,
                    },
                    RepositoryPath::parse("blocked/outcomes.json")
                        .expect("the blocked generated path must parse"),
                    limit,
                );

                let outcome = executor.execute_generated(generated);

                let error = outcome.expect_err("a file parent must refuse before spawn");

                let Error::GeneratedArtifactSetup { cause, .. } = error else {
                    panic!("unexpected generated artifact refusal: {error}");
                };
                assert!(matches!(cause, ArtifactCause::NotDirectory { .. }));
            }
        }

        mod artifact_executor {
            mod execute_artifact {
                use crate::process::tests::artifact_creation;

                #[test]
                fn preserves_every_filesystem_boundary_refusal() {
                    artifact_creation::assert_artifact_execution_boundary_refusals(0);
                }
            }
        }
    }

    #[cfg(unix)]
    #[expect(
        clippy::shadow_unrelated,
        reason = "the refusal matrix uses independent exact filesystem scenarios"
    )]
    pub(in crate::process) mod generated_artifact_execution {
        use super::request;
        use crate::failure::FailureClass;
        use crate::model::repository::{AbsolutePath, RepositoryPath};
        use crate::model::task::{self, Capture, FailedExit, Observation};
        use crate::process::{
            ArtifactCause, ArtifactExecutor as _, BorrowedFd, Cancellation, CancellationCause,
            ChildExecution, ChildResolution, ChildResult, Completion, DrainFailure, DrainedChild,
            Errno, Error, Executor as _, GeneratedArtifactCancellation,
            GeneratedArtifactChildFailure, GeneratedArtifactFailure, GeneratedArtifactOperations,
            GeneratedArtifactRequest, GeneratedArtifactSpawnFailure, GeneratedChildState,
            OrdinaryChildFailure, OwnedChildDrain, OwnedFd, PartialArtifact,
            PreparedArtifactParent, ProcessArtifactExecutor, ReapedChild, SpawnFailure, Stat,
            SystemGeneratedArtifactOperations, artifact_identity, drain_cancellable_captured_child,
            execute_captured_child_state, finish_cancelled_generated_artifact,
            finish_generated_artifact_with_operations, finish_generated_artifact_with_transition,
            finish_generated_cancellable_drain, finish_generated_never_started,
            generated_artifact_child_error, generated_leaf_open_cause, spawn_child,
            wait_for_process_identity,
        };
        use core::error::Error as CoreError;
        use core::num::{NonZeroU8, NonZeroU64};
        use core::ptr;
        use core::sync::atomic::Ordering;
        use core::time::Duration;
        use rustix::fs::{AtFlags, CWD, Mode, OFlags, fstat, openat, statat};
        use std::fs::{self, File, OpenOptions};
        use std::io::{self, Write as _, copy};
        use std::os::fd::AsFd;
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        use std::path::Path;
        use std::process::Command;
        use std::sync::mpsc;
        use std::thread;

        fn limit(value: u64) -> NonZeroU64 {
            NonZeroU64::new(value).expect("the artifact limit must be non-zero")
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum FailurePoint {
            Revalidate(u8),
            InspectLeaf,
            OpenLeaf,
            VerifyFlags(u8),
            InspectDescriptor(u8),
            NegativeSize(u8),
            RewindInitial,
            RewindFinal,
        }

        struct ScriptedGeneratedOperations {
            failure: FailurePoint,
            revalidations: u8,
            flag_checks: u8,
            descriptor_inspections: u8,
            system: SystemGeneratedArtifactOperations,
        }

        impl ScriptedGeneratedOperations {
            const fn failing(failure: FailurePoint) -> Self {
                Self {
                    failure,
                    revalidations: 0,
                    flag_checks: 0,
                    descriptor_inspections: 0,
                    system: SystemGeneratedArtifactOperations,
                }
            }
        }

        impl GeneratedArtifactOperations for ScriptedGeneratedOperations {
            fn revalidate(
                &mut self,
                prepared: &PreparedArtifactParent<'_>,
            ) -> Result<(), ArtifactCause> {
                let ordinal = self.revalidations;
                self.revalidations = self.revalidations.wrapping_add(1);
                if self.failure == FailurePoint::Revalidate(ordinal) {
                    Err(ArtifactCause::Io {
                        operation: "revalidate generated artifact",
                        detail: "refused".to_owned(),
                    })
                } else {
                    self.system.revalidate(prepared)
                }
            }

            fn inspect_leaf(&mut self, parent: BorrowedFd<'_>, leaf: &str) -> Result<Stat, Errno> {
                if self.failure == FailurePoint::InspectLeaf {
                    Err(Errno::BADF)
                } else {
                    self.system.inspect_leaf(parent, leaf)
                }
            }

            fn open_leaf(&mut self, parent: BorrowedFd<'_>, leaf: &str) -> Result<OwnedFd, Errno> {
                if self.failure == FailurePoint::OpenLeaf {
                    Err(Errno::BADF)
                } else {
                    self.system.open_leaf(parent, leaf)
                }
            }

            fn verify_flags(
                &mut self,
                descriptor: &dyn AsFd,
                path: &Path,
            ) -> Result<(), ArtifactCause> {
                let ordinal = self.flag_checks;
                self.flag_checks = self.flag_checks.wrapping_add(1);
                if self.failure == FailurePoint::VerifyFlags(ordinal) {
                    Err(ArtifactCause::Io {
                        operation: "inspect generated artifact flags",
                        detail: "refused".to_owned(),
                    })
                } else {
                    self.system.verify_flags(descriptor, path)
                }
            }

            fn inspect_descriptor(&mut self, descriptor: &dyn AsFd) -> Result<Stat, Errno> {
                let ordinal = self.descriptor_inspections;
                self.descriptor_inspections = self.descriptor_inspections.wrapping_add(1);
                let mut stat = self.system.inspect_descriptor(descriptor)?;
                if self.failure == FailurePoint::InspectDescriptor(ordinal) {
                    return Err(Errno::BADF);
                }
                if self.failure == FailurePoint::NegativeSize(ordinal) {
                    stat.st_size = -1;
                }
                Ok(stat)
            }

            fn rewind_initial(&mut self, file: &mut File) -> io::Result<()> {
                if self.failure == FailurePoint::RewindInitial {
                    Err(io::Error::other("initial rewind refused"))
                } else {
                    self.system.rewind_initial(file)
                }
            }

            fn rewind_final(&mut self, file: &mut File) -> io::Result<()> {
                if self.failure == FailurePoint::RewindFinal {
                    Err(io::Error::other("final rewind refused"))
                } else {
                    self.system.rewind_final(file)
                }
            }
        }

        fn executor(
            aggregate_limit: u64,
        ) -> (tempfile::TempDir, AbsolutePath, ProcessArtifactExecutor) {
            let directory = tempfile::tempdir().expect("the owned root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root must be owner-only");
            let root = AbsolutePath::parse(
                directory
                    .path()
                    .to_str()
                    .expect("the owned root path must be UTF-8"),
            )
            .expect("the owned root must parse");
            let executor = ProcessArtifactExecutor::new(root.clone(), limit(aggregate_limit))
                .expect("the executor must open the owned root");
            (directory, root, executor)
        }

        #[test]
        fn process_artifact_executor_uses_owned_prestart_cancellation() {
            let (_directory, _root, executor) = executor(64);
            let cancellation = Cancellation::new();
            cancellation.request();

            let outcome = executor
                .execute_cancellable(&request("true", &[]), &cancellation)
                .expect("the artifact executor cancellation must complete");

            assert!(outcome.is_cancelled());
            assert!(outcome.completed().is_none());
        }

        fn generated_request(
            executor: &ProcessArtifactExecutor,
            directory: &Path,
            script: &str,
            output: &str,
            local_limit: u64,
        ) -> GeneratedArtifactRequest {
            let mut child = request("sh", &["-c", script]);
            child.directory = directory.to_path_buf();
            executor.generated_request(
                child,
                RepositoryPath::parse(output).expect("the generated path must parse"),
                limit(local_limit),
            )
        }

        fn child_parent_request(
            executor: &ProcessArtifactExecutor,
            directory: &Path,
            script: &str,
            output: &str,
        ) -> GeneratedArtifactRequest {
            let mut child = request("sh", &["-c", script]);
            child.directory = directory.to_path_buf();
            executor.child_parent_generated_request(
                RepositoryPath::parse(output).expect("the generated path must parse"),
                limit(64),
                |_output| child,
            )
        }

        #[test]
        fn refuses_a_child_created_parent_for_a_root_leaf() {
            let (directory, _root, executor) = executor(128);
            let generated =
                child_parent_request(&executor, directory.path(), "true", "outcomes.json");

            let error = executor
                .execute_generated(generated)
                .expect_err("a root leaf has no delegated parent");

            assert!(matches!(
                generated_setup(error).1,
                ArtifactCause::Io {
                    operation: "bind child-created artifact parent",
                    ..
                }
            ));
        }

        #[test]
        fn distinguishes_delegated_parent_absence_refusals() {
            let (directory, _root, executor) = executor(128);
            let directory_witness = directory.path().join("directory-witness");
            fs::create_dir_all(&directory_witness).expect("the directory witness must build");
            fs::set_permissions(&directory_witness, fs::Permissions::from_mode(0o700))
                .expect("the directory witness must be owner-only");
            let symlink_witness = directory.path().join("symlink-witness");
            symlink(&directory_witness, &symlink_witness).expect("the symlink witness must build");
            let directory_stat = statat(CWD, &directory_witness, AtFlags::SYMLINK_NOFOLLOW)
                .expect("the directory witness must inspect");
            let symlink_stat = statat(CWD, &symlink_witness, AtFlags::SYMLINK_NOFOLLOW)
                .expect("the symlink witness must inspect");
            let output = executor.root.bind(
                RepositoryPath::parse("prepared/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (prepared, segment) = executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the prepared prefix must build");

            let symlink_error = prepared
                .verify_generated_parent_absent_with(&segment, &mut |_parent, _child, _flags| {
                    Ok(symlink_stat)
                })
                .expect_err("a delegated symlink must refuse");
            let existing_error = prepared
                .verify_generated_parent_absent_with(&segment, &mut |_parent, _child, _flags| {
                    Ok(directory_stat)
                })
                .expect_err("an existing delegated parent must refuse");
            let inspection_error = prepared
                .verify_generated_parent_absent_with(&segment, &mut |_parent, _child, _flags| {
                    Err(Errno::IO)
                })
                .expect_err("an uninspectable delegated parent must refuse");
            prepared
                .verify_generated_parent_absent_with(&segment, &mut |_parent, _child, _flags| {
                    Err(Errno::NOENT)
                })
                .expect("an absent delegated parent must pass");

            assert!(matches!(symlink_error, ArtifactCause::Symlink { .. }));
            assert!(matches!(
                existing_error,
                ArtifactCause::Existing { .. } | ArtifactCause::Rollback { .. }
            ));
            assert!(matches!(
                inspection_error,
                ArtifactCause::Io { .. } | ArtifactCause::Rollback { .. }
            ));
        }

        fn refuses_delegated_parent_revalidation_and_open_operations() {
            let (directory, _root, executor) = executor(128);
            let output = executor.root.bind(
                RepositoryPath::parse("prepared/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (prepared, segment) = executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the prepared prefix must build");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("the root mode must widen");
            let revalidation_error = prepared
                .verify_generated_parent_absent_with(&segment, &mut |_parent, _child, _flags| {
                    Err(Errno::NOENT)
                })
                .expect_err("a widened root must refuse delegated setup");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the root mode must restore");
            assert!(matches!(
                revalidation_error,
                ArtifactCause::Rollback { .. } | ArtifactCause::WrongMode { .. }
            ));
            drop(prepared);

            let output = executor.root.bind(
                RepositoryPath::parse("second/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (mut prepared, segment) = executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the second prefix must build");
            let open_error = prepared
                .open_generated_parent_with_operations(
                    &segment,
                    &mut |_parent, _child, _flags| Err(Errno::NOENT),
                    &mut |_descriptor| Err(Errno::BADF),
                )
                .expect_err("an absent completed parent must refuse");
            assert!(matches!(open_error, ArtifactCause::Io { .. }));
            drop(prepared);

            let output = executor.root.bind(
                RepositoryPath::parse("third/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (mut prepared, segment) = executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the third prefix must build");
            fs::create_dir_all(directory.path().join("third/generated"))
                .expect("the delegated parent must build");
            fs::set_permissions(
                directory.path().join("third/generated"),
                fs::Permissions::from_mode(0o700),
            )
            .expect("the delegated parent must be owner-only");
            let inspect_error = prepared
                .open_generated_parent_with_operations(
                    &segment,
                    &mut |parent, child, flags| openat(parent, child, flags, Mode::empty()),
                    &mut |_descriptor| Err(Errno::BADF),
                )
                .expect_err("an uninspectable completed parent must refuse");
            assert!(matches!(inspect_error, ArtifactCause::Io { .. }));
            drop(prepared);

            let output = executor.root.bind(
                RepositoryPath::parse("fourth/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (mut prepared, segment) = executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the fourth prefix must build");
            let wide = directory.path().join("fourth/generated");
            fs::create_dir_all(&wide).expect("the wide delegated parent must build");
            fs::set_permissions(&wide, fs::Permissions::from_mode(0o755))
                .expect("the delegated parent mode must widen");
            let mode_error = prepared
                .open_generated_parent(&segment)
                .expect_err("a wide delegated parent must refuse");
            assert!(matches!(mode_error, ArtifactCause::WrongMode { .. }));
        }

        #[expect(
            clippy::too_many_lines,
            reason = "one ordered refusal matrix shares a single descriptor-authority fixture"
        )]
        fn propagates_delegated_parent_authority_refusals() {
            let (_first_directory, _first_root, first) = executor(128);
            let (_second_directory, _second_root, second) = executor(128);
            let foreign = second.root.bind(
                RepositoryPath::parse("prepared/generated/outcomes.json")
                    .expect("the foreign path must parse"),
            );

            let foreign_error = first
                .root
                .prepare_before_child_parent(&foreign)
                .expect_err("a foreign delegated path must refuse");

            assert!(matches!(foreign_error, ArtifactCause::ForeignRoot { .. }));

            let (directory, _root, descriptor_executor) = executor(128);
            let output = descriptor_executor.root.bind(
                RepositoryPath::parse("prepared/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (mut prepared, segment) = descriptor_executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the prepared prefix must build");
            fs::create_dir_all(directory.path().join("prepared/generated"))
                .expect("the delegated parent must build");
            fs::set_permissions(
                directory.path().join("prepared/generated"),
                fs::Permissions::from_mode(0o700),
            )
            .expect("the delegated parent must be owner-only");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("the root mode must widen");

            let revalidation_error = prepared
                .open_generated_parent(&segment)
                .expect_err("a widened root must refuse delegated opening");

            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the root mode must restore");
            assert!(matches!(
                revalidation_error,
                ArtifactCause::WrongMode { .. }
            ));
            drop(prepared);

            let output = descriptor_executor.root.bind(
                RepositoryPath::parse("second/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (mut prepared, segment) = descriptor_executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the second prefix must build");
            fs::create_dir_all(directory.path().join("second/generated"))
                .expect("the second delegated parent must build");
            fs::set_permissions(
                directory.path().join("second/generated"),
                fs::Permissions::from_mode(0o700),
            )
            .expect("the second delegated parent must be owner-only");

            let flag_error = prepared
                .open_generated_parent_with_operations(
                    &segment,
                    &mut |parent, child, _flags| {
                        openat(
                            parent,
                            child,
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                            Mode::empty(),
                        )
                    },
                    &mut |descriptor| fstat(descriptor),
                )
                .expect_err("a delegated descriptor without close-on-exec must refuse");

            assert!(matches!(
                flag_error,
                ArtifactCause::MissingCloseOnExec { .. }
            ));
            drop(prepared);

            let output = descriptor_executor.root.bind(
                RepositoryPath::parse("third/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (mut prepared, segment) = descriptor_executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the third prefix must build");
            let delegated = directory.path().join("third/generated");
            fs::create_dir_all(&delegated).expect("the third delegated parent must build");
            fs::set_permissions(&delegated, fs::Permissions::from_mode(0o700))
                .expect("the third delegated parent must be owner-only");
            let witness = directory.path().join("identity-witness");
            fs::create_dir_all(&witness).expect("the identity witness must build");
            fs::set_permissions(&witness, fs::Permissions::from_mode(0o700))
                .expect("the identity witness must be owner-only");
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let witness_descriptor = openat(CWD, &witness, flags, Mode::empty())
                .expect("the identity witness must open");
            let witness_stat =
                fstat(&witness_descriptor).expect("the identity witness must inspect");
            prepared
                .root
                .pin_parent(
                    Path::new("third/generated"),
                    &delegated,
                    &witness_descriptor,
                    artifact_identity(&witness_stat),
                    true,
                )
                .expect("the conflicting parent identity must pin");

            let identity_error = prepared
                .open_generated_parent(&segment)
                .expect_err("a conflicting delegated identity must refuse");

            assert!(matches!(
                identity_error,
                ArtifactCause::IdentityChanged { .. }
            ));
        }

        fn refuses_a_missing_completed_child_parent() {
            let (_directory, _root, executor) = executor(128);
            let output = executor.root.bind(
                RepositoryPath::parse("prepared/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (prepared, segment) = executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the prepared prefix must build");
            prepared
                .verify_generated_parent_absent(&segment)
                .expect("the delegated parent must begin absent");
            let mut started = prepared.commit_started_with_child_parent(Some(segment));
            let mut operations = SystemGeneratedArtifactOperations;

            let error = finish_generated_artifact_with_operations(
                &mut started,
                &output,
                limit(64),
                &executor.budget,
                Box::new(|_file| {}),
                &mut operations,
            )
            .expect_err("a missing completed parent must refuse finalization");
            drop(started);

            assert!(matches!(error, ArtifactCause::Io { .. }));
        }

        #[test]
        fn treats_a_cancelled_child_created_parent_as_optional() {
            let (directory, _root, executor) = executor(128);
            let output = executor.root.bind(
                RepositoryPath::parse("prepared/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (prepared, segment) = executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the prepared prefix must build");
            prepared
                .verify_generated_parent_absent(&segment)
                .expect("the delegated parent must begin absent");
            let mut started = prepared.commit_started_with_child_parent(Some(segment));

            let partial = finish_cancelled_generated_artifact(
                &mut started,
                &output,
                limit(64),
                &executor.budget,
            )
            .expect("an absent cancelled parent must be valid");

            assert!(partial.is_none());
            drop(started);

            let output = executor.root.bind(
                RepositoryPath::parse("second/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (prepared, segment) = executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the second prefix must build");
            let mut started = prepared.commit_started_with_child_parent(Some(segment));

            let inspection_error = started
                .open_optional_child_parent_with(&mut |_parent, _child, _flags| Err(Errno::IO))
                .expect_err("an uninspectable optional parent must refuse");

            assert!(matches!(inspection_error, ArtifactCause::Io { .. }));
            drop(started);

            let output = executor.root.bind(
                RepositoryPath::parse("third/generated/outcomes.json")
                    .expect("the generated path must parse"),
            );
            let (prepared, segment) = executor
                .root
                .prepare_before_child_parent(&output)
                .expect("the third prefix must build");
            let mut started = prepared.commit_started_with_child_parent(Some(segment));
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("the root mode must widen");

            let revalidation_error = finish_cancelled_generated_artifact(
                &mut started,
                &output,
                limit(64),
                &executor.budget,
            )
            .expect_err("a widened root must refuse optional opening");

            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the root mode must restore");
            drop(started);
            assert!(matches!(
                revalidation_error,
                ArtifactCause::WrongMode { .. }
            ));
        }

        fn cancel_admitted_generated(
            executor: &ProcessArtifactExecutor,
            request: GeneratedArtifactRequest,
            cancellation: &Cancellation,
            sentinel: &Path,
            release: &Path,
        ) -> (
            Result<
                ChildExecution<
                    super::super::GeneratedArtifactResult,
                    GeneratedArtifactCancellation,
                >,
                Error,
            >,
            bool,
        ) {
            const ADMISSION_ATTEMPTS: usize = 1_000;
            const STOP_ATTEMPTS: usize = 100;

            thread::scope(|scope| {
                let execution =
                    scope.spawn(|| executor.execute_generated_cancellable(request, cancellation));
                let pid = wait_for_process_identity(sentinel, release, ADMISSION_ATTEMPTS)
                    .expect("the process identity wait must release or publish");
                cancellation.request();
                let mut stopped = false;
                if let Some(process_id) = pid.as_deref() {
                    for _attempt in 0..STOP_ATTEMPTS {
                        let status = Command::new("kill")
                            .args(["-0", process_id])
                            .status()
                            .expect("the process observation must execute");
                        if !status.success() {
                            stopped = true;
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                if !stopped && pid.is_some() {
                    fs::write(release, b"release")
                        .expect("the bounded Red escape must release natural completion");
                }
                let outcome = execution
                    .join()
                    .expect("the generated execution worker must not panic");
                (outcome, stopped)
            })
        }

        #[test]
        fn incomplete_process_identity_releases_and_joins_its_waiter() {
            let fixture = tempfile::tempdir().expect("the record fixture must exist");
            let sentinel = fixture.path().join("admitted.pid");
            let release = fixture.path().join("release");
            fs::write(&sentinel, b"").expect("the incomplete record must exist");

            let record = thread::scope(|scope| {
                let waiter = scope.spawn(|| {
                    while !release.exists() {
                        thread::sleep(Duration::from_millis(1));
                    }
                });
                let record = wait_for_process_identity(&sentinel, &release, 1)
                    .expect("the incomplete record wait must release");
                waiter.join().expect("the released waiter must join");
                record
            });

            assert_eq!(record, None);
            assert_eq!(
                fs::read(release).expect("the release record must remain"),
                b"release"
            );
        }

        #[test]
        fn incomplete_process_identity_retains_release_refusal() {
            let fixture = tempfile::tempdir().expect("the record fixture must exist");
            let sentinel = fixture.path().join("admitted.pid");
            let release = fixture.path().join("missing/release");
            fs::write(&sentinel, b"").expect("the incomplete record must exist");

            let error = wait_for_process_identity(&sentinel, &release, 1)
                .expect_err("the missing release parent must refuse");

            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert!(!release.exists());
        }

        #[test]
        fn retains_generated_owned_drain_refusals() {
            let (directory, _root, executor) = executor(64);
            let generated =
                generated_request(&executor, directory.path(), "true", "output.json", 8);
            let mut child = spawn_child(generated.child()).expect("the drain child must start");
            drop(child.stdout.take());
            let (sender, receiver) = mpsc::channel();

            let pipe_failure = match drain_cancellable_captured_child(
                &mut child,
                generated.child(),
                sender,
                &receiver,
            ) {
                Ok(_drained) => panic!("the missing stdout pipe must refuse"),
                Err(failure) => failure,
            };
            child
                .wait()
                .expect("the refused child must still be reaped");
            let lifecycle = finish_generated_cancellable_drain(&generated, Err(pipe_failure))
                .expect_err("the lifecycle refusal must retain generated evidence");

            assert!(matches!(lifecycle, Error::GeneratedArtifactChild { .. }));

            let empty = Capture::new("", 0).expect("the empty capture must build");
            let drain = OwnedChildDrain {
                drained: DrainedChild {
                    stdout: Ok(Err(DrainFailure {
                        detail: "injected stdout refusal".to_owned(),
                        partial: empty.clone(),
                    })),
                    stderr: Ok(Ok(empty)),
                    reaped: ReapedChild {
                        status: Command::new("true")
                            .status()
                            .expect("the status witness must execute"),
                        recovery_failure: None,
                    },
                    lifecycle: None,
                },
                resolution: ChildResolution::Completed,
            };

            let capture = finish_generated_cancellable_drain(&generated, Ok(drain))
                .expect_err("the stdout refusal must retain generated evidence");

            assert!(matches!(capture, Error::GeneratedArtifactChild { .. }));
        }

        fn generated_failure(error: Error) -> GeneratedArtifactFailure {
            let Error::GeneratedArtifact { failure } = error else {
                panic!("unexpected generated artifact refusal: {error}");
            };
            *failure
        }

        fn generated_setup(error: Error) -> (GeneratedArtifactRequest, ArtifactCause) {
            let Error::GeneratedArtifactSetup { request, cause } = error else {
                panic!("unexpected generated setup refusal: {error}");
            };
            (*request, cause)
        }

        fn generated_spawn(error: Error) -> GeneratedArtifactSpawnFailure {
            let Error::GeneratedArtifactSpawn { failure } = error else {
                panic!("unexpected generated spawn refusal: {error}");
            };
            *failure
        }

        fn generated_child(error: Error) -> GeneratedArtifactChildFailure {
            let Error::GeneratedArtifactChild { failure } = error else {
                panic!("unexpected generated child refusal: {error}");
            };
            *failure
        }

        #[test]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the absence probes intentionally retain setup exclusion through each refusal"
        )]
        fn retains_generated_leaf_absence_operation_refusals() {
            for failure in [FailurePoint::Revalidate(0), FailurePoint::InspectLeaf] {
                let (directory, _root, executor) = executor(64);
                let generated =
                    generated_request(&executor, directory.path(), "true", "nested/output.json", 8);
                let output = generated.output().clone();
                let prepared = executor
                    .root
                    .prepare_parent(&output)
                    .expect("the generated parent must prepare");
                let mut operations = ScriptedGeneratedOperations::failing(failure);

                let error = prepared
                    .verify_generated_leaf_absent_with(&mut operations)
                    .expect_err("the injected absence operation must refuse");

                assert!(matches!(error, ArtifactCause::Io { .. }));
            }

            let (directory, _root, executor) = executor(64);
            let generated =
                generated_request(&executor, directory.path(), "true", "existing.json", 8);
            let output = generated.output().clone();
            let prepared = executor
                .root
                .prepare_parent(&output)
                .expect("the generated parent must prepare");
            fs::write(generated.output().path(), b"existing")
                .expect("the existing leaf must be writable");

            let error = prepared
                .verify_generated_leaf_absent()
                .expect_err("an existing generated leaf must refuse");

            assert_eq!(
                error,
                ArtifactCause::Existing {
                    path: directory.path().join("existing.json"),
                }
            );
        }

        #[expect(
            clippy::significant_drop_tightening,
            reason = "the open probes intentionally retain generated-parent authority"
        )]
        fn retains_generated_leaf_open_operation_refusals() {
            let failures = [
                FailurePoint::Revalidate(0),
                FailurePoint::InspectLeaf,
                FailurePoint::OpenLeaf,
                FailurePoint::VerifyFlags(0),
                FailurePoint::InspectDescriptor(0),
                FailurePoint::NegativeSize(0),
            ];
            for failure in failures {
                let (directory, _root, executor) = executor(64);
                let generated =
                    generated_request(&executor, directory.path(), "true", "output.json", 8);
                let output = generated.output().clone();
                let prepared = executor
                    .root
                    .prepare_parent(&output)
                    .expect("the generated parent must prepare");
                prepared
                    .verify_generated_leaf_absent()
                    .expect("the generated leaf must begin absent");
                let started = prepared.commit_started();
                fs::write(generated.output().path(), b"data")
                    .expect("the generated leaf must be writable");
                fs::set_permissions(generated.output().path(), fs::Permissions::from_mode(0o600))
                    .expect("the generated leaf must be owner-only");
                let mut operations = ScriptedGeneratedOperations::failing(failure);

                let error = started
                    .prepared
                    .open_generated_leaf_with(&mut operations)
                    .expect_err("the injected open operation must refuse");

                assert!(matches!(error, ArtifactCause::Io { .. }));
            }
        }

        #[test]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "each injected refusal retains parent authority through observation"
        )]
        fn retains_optional_generated_leaf_operation_refusals() {
            for failure in [FailurePoint::Revalidate(0), FailurePoint::InspectLeaf] {
                let (directory, _root, executor) = executor(64);
                let generated =
                    generated_request(&executor, directory.path(), "true", "output.json", 8);
                let output = generated.output().clone();
                let prepared = executor
                    .root
                    .prepare_parent(&output)
                    .expect("the generated parent must prepare")
                    .commit_started();
                let mut operations = ScriptedGeneratedOperations::failing(failure);

                let error = prepared
                    .prepared
                    .open_optional_generated_leaf_with(&mut operations)
                    .expect_err("the injected optional-open operation must refuse");

                assert!(matches!(error, ArtifactCause::Io { .. }));
            }
        }

        #[test]
        fn classifies_every_generated_leaf_open_refusal() {
            let (directory, _root, executor) = executor(64);
            let link = directory.path().join("link");
            let folder = directory.path().join("folder");
            let regular = directory.path().join("regular");
            symlink("missing", &link).expect("the symlink witness must exist");
            fs::create_dir_all(&folder).expect("the directory witness must exist");
            fs::write(&regular, b"data").expect("the regular witness must exist");
            let parent = executor.root.directory.as_fd();

            let link_error = generated_leaf_open_cause(parent, "link", &link, Errno::BADF);
            let folder_error = generated_leaf_open_cause(parent, "folder", &folder, Errno::BADF);
            let regular_error = generated_leaf_open_cause(parent, "regular", &regular, Errno::BADF);
            let missing_error = generated_leaf_open_cause(
                parent,
                "missing",
                &directory.path().join("missing"),
                Errno::BADF,
            );

            assert!(matches!(link_error, ArtifactCause::Symlink { .. }));
            assert!(matches!(folder_error, ArtifactCause::WrongType { .. }));
            assert!(matches!(regular_error, ArtifactCause::Io { .. }));
            assert!(matches!(missing_error, ArtifactCause::Io { .. }));
        }

        #[test]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the finalization probes intentionally retain generated-parent authority"
        )]
        fn refunds_after_every_generated_finalization_operation_refusal() {
            let failures = [
                FailurePoint::RewindInitial,
                FailurePoint::Revalidate(1),
                FailurePoint::VerifyFlags(1),
                FailurePoint::InspectDescriptor(1),
                FailurePoint::NegativeSize(1),
                FailurePoint::RewindFinal,
            ];
            for failure in failures {
                let (directory, _root, executor) = executor(64);
                let generated =
                    generated_request(&executor, directory.path(), "true", "output.json", 8);
                let output = generated.output().clone();
                let prepared = executor
                    .root
                    .prepare_parent(&output)
                    .expect("the generated parent must prepare");
                prepared
                    .verify_generated_leaf_absent()
                    .expect("the generated leaf must begin absent");
                let mut started = prepared.commit_started();
                fs::write(generated.output().path(), b"data")
                    .expect("the generated leaf must be writable");
                fs::set_permissions(generated.output().path(), fs::Permissions::from_mode(0o600))
                    .expect("the generated leaf must be owner-only");
                let mut operations = ScriptedGeneratedOperations::failing(failure);

                let error = finish_generated_artifact_with_operations(
                    &mut started,
                    generated.output(),
                    generated.limit(),
                    &executor.budget,
                    Box::new(|_file| {}),
                    &mut operations,
                )
                .expect_err("the injected finalization operation must refuse");
                drop(started);

                assert!(matches!(error, ArtifactCause::Io { .. }));
                assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
            }
        }

        #[test]
        fn rolls_back_nested_setup_when_the_generated_child_never_starts() {
            let (directory, _root, executor) = executor(64);
            let mut child = request("rti-nonexistent-generated-child", &["--probe"]);
            child.directory = directory.path().to_path_buf();
            let generated = executor.generated_request(
                child,
                RepositoryPath::parse("nested/output.json").expect("the generated path must parse"),
                limit(8),
            );
            let evidence = generated.clone();
            let retry = generated.clone();

            let error = executor
                .execute_generated(generated)
                .expect_err("the nonexistent child must refuse before start");
            let display = error.to_string();
            let class = error.class();
            let source = error.source().map(ToString::to_string);
            let Error::GeneratedArtifactSpawn {
                failure: spawn_evidence,
            } = &error
            else {
                panic!("the nonexistent child must retain generated spawn evidence");
            };
            let nested: &(dyn CoreError + 'static) = spawn_evidence.cause();
            assert!(ptr::addr_eq(
                error
                    .source()
                    .expect("the outer refusal must expose its cause"),
                nested
            ));
            let failure = generated_spawn(error);

            assert_eq!(failure.request(), &evidence);
            assert_eq!(failure.cause().command(), evidence.child().rendered());
            assert!(!failure.cause().detail().is_empty());
            assert_eq!(failure.rollback_refusals().count(), 0);
            assert_eq!(
                display,
                format!(
                    "{} could not start generated output at {}",
                    evidence.child().rendered(),
                    evidence.output().path().display()
                )
            );
            assert_eq!(source, Some(failure.cause().to_string()));
            assert_eq!(class, FailureClass::Tooling);
            assert!(!directory.path().join("nested").exists());
            assert_eq!(
                fs::read_dir(directory.path())
                    .expect("the owned root must remain readable")
                    .count(),
                0
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);

            let (retried, retry_cause) = generated_setup(
                executor
                    .execute_generated(retry)
                    .expect_err("the consumed request clone must refuse before setup"),
            );
            assert_eq!(retried, evidence);
            assert_eq!(
                retry_cause,
                ArtifactCause::ConsumedRequest {
                    path: directory.path().join("nested/output.json")
                }
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the rollback test intentionally retains its setup guard through refusal"
        )]
        fn retains_nonempty_rollback_evidence_when_spawn_cleanup_refuses() {
            let (directory, _root, executor) = executor(64);
            let generated =
                generated_request(&executor, directory.path(), "true", "nested/output.json", 8);
            let evidence = generated.clone();
            let output = generated.output().clone();
            let prepared = executor
                .root
                .prepare_parent(&output)
                .expect("the generated parent must prepare");
            prepared
                .verify_generated_leaf_absent()
                .expect("the generated leaf must remain absent");
            fs::write(directory.path().join("nested/blocker"), b"retained")
                .expect("the rollback blocker must exist");
            let spawn = SpawnFailure::new("missing --probe".to_owned(), "refused".to_owned());

            let error = finish_generated_never_started(prepared, generated, spawn);
            let display = error.to_string();
            let failure = generated_spawn(error);
            let refusals = failure.rollback_refusals().collect::<Vec<_>>();
            let refusal = refusals
                .first()
                .expect("the non-empty rollback carrier must expose its head");

            assert_eq!(failure.request(), &evidence);
            assert_eq!(failure.cause().command(), "missing --probe");
            assert_eq!(failure.cause().detail(), "refused");
            assert_eq!(refusals.len(), 1);
            assert_eq!(refusal.operation, "remove created artifact parent");
            assert_eq!(refusal.path, directory.path().join("nested"));
            assert!(!refusal.detail.is_empty());
            assert_eq!(
                display,
                format!(
                    "{} could not start generated output at {}; setup rollback was incomplete",
                    evidence.child().rendered(),
                    evidence.output().path().display()
                )
            );
            assert_eq!(
                fs::read(directory.path().join("nested/blocker"))
                    .expect("the rollback blocker must remain"),
                b"retained"
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn retains_request_and_residue_after_a_started_child_refuses_capture() {
            let (directory, _root, executor) = executor(64);
            let mut child = request(
                "sh",
                &[
                    "-c",
                    concat!(
                        "umask 077; printf retained > nested/output.json; ",
                        "printf started > sentinel"
                    ),
                ],
            );
            child.directory = directory.path().to_path_buf();
            child.stdout_capture = super::super::StdoutCapture::Structured;
            let generated = executor.generated_request(
                child,
                RepositoryPath::parse("nested/output.json").expect("the generated path must parse"),
                limit(8),
            );
            let evidence = generated.clone();

            let error = executor
                .execute_generated_with(
                    generated,
                    Box::new(|request| match execute_captured_child_state(request) {
                        GeneratedChildState::StartedAndQuiescent(Ok(_child)) => {
                            GeneratedChildState::StartedAndQuiescent(Err(
                                OrdinaryChildFailure::Capture {
                                    command: request.rendered(),
                                    source: task::Error::CaptureShrank {
                                        retained: 1,
                                        total: 0,
                                    },
                                },
                            ))
                        }
                        state @ (GeneratedChildState::NeverStarted(_)
                        | GeneratedChildState::StartedAndQuiescent(Err(_))) => state,
                    }),
                )
                .expect_err("the structured capture projection must refuse");
            let display = error.to_string();
            let source = error.source().map(ToString::to_string);
            let failure = generated_child(error);

            assert_eq!(failure.request(), &evidence);
            assert!(matches!(failure.cause(), Error::Capture { .. }));
            assert_eq!(
                display,
                format!(
                    "{} could not complete generated output at {}",
                    evidence.child().rendered(),
                    evidence.output().path().display()
                )
            );
            assert_eq!(source, Some(failure.cause().to_string()));
            assert_eq!(
                fs::read(directory.path().join("nested/output.json"))
                    .expect("the child artifact must remain for cleanup"),
                b"retained"
            );
            assert_eq!(
                fs::read(directory.path().join("sentinel")).expect("the child must have started"),
                b"started"
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn preserves_every_closed_ordinary_child_refusal_exactly() {
            let (directory, _root, executor) = executor(64);
            let generated =
                generated_request(&executor, directory.path(), "true", "projection.json", 8);
            let command = generated.child().rendered();
            let capture = task::Error::CaptureShrank {
                retained: 1,
                total: 0,
            };
            let cases = [
                (
                    OrdinaryChildFailure::Capture {
                        command: command.clone(),
                        source: capture.clone(),
                    },
                    Error::Capture {
                        command: command.clone(),
                        source: capture,
                    },
                ),
                (
                    OrdinaryChildFailure::ReadStdout {
                        command: command.clone(),
                        detail: "stdout refused".to_owned(),
                    },
                    Error::ReadStdout {
                        command: command.clone(),
                        detail: "stdout refused".to_owned(),
                    },
                ),
                (
                    OrdinaryChildFailure::ReadStderr {
                        command: command.clone(),
                        detail: "stderr refused".to_owned(),
                    },
                    Error::ReadStderr {
                        command: command.clone(),
                        detail: "stderr refused".to_owned(),
                    },
                ),
                (
                    OrdinaryChildFailure::Lifecycle {
                        command: command.clone(),
                        operation: "reap child",
                        detail: "wait refused".to_owned(),
                    },
                    Error::Lifecycle {
                        command,
                        operation: "reap child",
                        detail: "wait refused".to_owned(),
                    },
                ),
            ];
            let expected_display = format!(
                "{} could not complete generated output at {}",
                generated.child().rendered(),
                generated.output().path().display()
            );

            for (ordinary, expected) in cases {
                let error = generated_artifact_child_error(generated.clone(), ordinary);
                let Error::GeneratedArtifactChild { failure } = &error else {
                    panic!("the closed projection must produce generated child evidence");
                };
                let source = error
                    .source()
                    .expect("the outer refusal must expose its cause");
                let nested: &(dyn CoreError + 'static) = failure.cause();
                let outer: &(dyn CoreError + 'static) = &error;

                assert_eq!(failure.request(), &generated);
                assert_eq!(failure.cause(), &expected);
                assert_eq!(error.to_string(), expected_display);
                assert!(ptr::addr_eq(source, nested));
                assert!(!ptr::addr_eq(source, outer));
            }
        }

        #[test]
        fn reopens_one_generated_artifact_through_its_executor() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                "umask 077; printf complete > generated.json",
                "generated.json",
                8,
            );
            let evidence = generated.clone();

            let result = executor
                .execute_generated(generated)
                .expect("the generated artifact must reopen");
            let mut reader = result.artifact().reader();
            let mut bytes = Vec::new();
            copy(&mut reader, &mut bytes).expect("the retained reader must start at byte zero");

            assert_eq!(result.request(), &evidence);
            assert_eq!(result.child().completion, Completion::Succeeded);
            assert_eq!(
                result.child().observation,
                super::super::captured_observation(
                    evidence.child(),
                    Capture::empty(),
                    Capture::empty(),
                )
            );
            assert_eq!(
                result.artifact().path(),
                directory.path().join("generated.json")
            );
            assert_eq!(result.artifact().total_bytes(), 8);
            assert_eq!(bytes, b"complete");
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 8);
        }

        #[test]
        fn distinguishes_independent_mintings_from_evidence_clones() {
            let (directory, _root, executor) = executor(64);
            let first = generated_request(&executor, directory.path(), "true", "first.json", 8);
            let clone = first.clone();
            let second = generated_request(&executor, directory.path(), "true", "first.json", 8);

            assert_eq!(first, clone);
            assert_ne!(first, second);
        }

        #[test]
        fn consumes_pre_start_cancellation_without_path_or_budget_mutation() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                "printf started > sentinel; umask 077; printf data > cancelled.json",
                "cancelled.json",
                8,
            );
            let retry = generated.clone();
            let evidence = generated.clone();
            let cancellation = Cancellation::new();
            cancellation.request();
            assert_eq!(cancellation.cause(), Some(CancellationCause::FailFast));

            let outcome = executor
                .execute_generated_cancellable(generated, &cancellation)
                .expect("pre-start cancellation must retain its request");

            let ChildExecution::Cancelled(cancelled) = outcome else {
                panic!("a requested cancellation must prevent generated child start");
            };
            assert_eq!(cancelled.request(), &evidence);
            assert!(cancelled.child().is_none());
            assert!(cancelled.partial().is_none());
            assert!(cancelled.partial_reader().is_none());
            assert_eq!(cancelled.aggregate_used_bytes(), 0);
            assert!(cancelled.belongs_to(&executor));
            assert!(!cancelled.request().output().path().exists());
            assert!(!directory.path().join("sentinel").exists());
            assert_eq!(executor.used_bytes(), 0);
            assert!(matches!(
                executor.execute_generated_cancellable(retry, &cancellation),
                Err(Error::GeneratedArtifactSetup {
                    cause: ArtifactCause::ConsumedRequest { .. },
                    ..
                })
            ));
        }

        #[test]
        fn cancels_an_admitted_generated_child_with_exact_partial_evidence() {
            let (directory, _root, executor) = executor(64);
            let fixture = tempfile::tempdir().expect("the cancellation fixture must exist");
            let sentinel = fixture.path().join("admitted.pid");
            let release = fixture.path().join("release");
            let output = directory.path().join("cancelled.json");
            let mut child = request(
                "sh",
                &[
                    "-c",
                    concat!(
                        "umask 077; printf partial > \"$OUTPUT\"; ",
                        "printf '%s' \"$$\" > \"${SENTINEL}.tmp\"; ",
                        "mv \"${SENTINEL}.tmp\" \"$SENTINEL\"; ",
                        "while [ ! -e \"$RELEASE\" ]; do sleep 0.01; done"
                    ),
                ],
            );
            child.directory = fixture.path().to_path_buf();
            child.environment = vec![
                ("OUTPUT".to_owned(), output.to_string_lossy().into_owned()),
                (
                    "SENTINEL".to_owned(),
                    sentinel.to_string_lossy().into_owned(),
                ),
                ("RELEASE".to_owned(), release.to_string_lossy().into_owned()),
            ];
            let generated = executor.generated_request(
                child,
                RepositoryPath::parse("cancelled.json")
                    .expect("the cancelled artifact path must parse"),
                limit(8),
            );
            let evidence = generated.clone();
            let cancellation = Cancellation::new();

            let (result, stopped) =
                cancel_admitted_generated(&executor, generated, &cancellation, &sentinel, &release);
            let outcome = result.expect("the generated cancellation boundary must not refuse");

            let ChildExecution::Cancelled(cancelled) = outcome else {
                panic!("an admitted generated child must retain active cancellation evidence");
            };
            assert!(stopped, "the admitted child must be stopped before return");
            assert_eq!(cancelled.request(), &evidence);
            assert!(cancelled.child().is_some());
            assert_eq!(
                cancelled
                    .partial()
                    .expect("the generated prefix must remain")
                    .total_bytes(),
                7
            );
            let mut reader = cancelled
                .partial_reader()
                .expect("the generated prefix must retain descriptor authority");
            let mut bytes = Vec::new();
            copy(&mut reader, &mut bytes)
                .expect("the cancelled prefix reader must start at byte zero");
            assert_eq!(bytes, b"partial");
            assert_eq!(
                fs::read(cancelled.request().output().path())
                    .expect("the cancelled prefix must remain readable"),
                b"partial"
            );
            assert_eq!(cancelled.aggregate_used_bytes(), 7);
            assert_eq!(executor.used_bytes(), 7);
            assert!(!release.exists());
        }

        #[test]
        fn cancels_an_admitted_generated_child_before_it_creates_a_leaf() {
            let (_directory, _root, executor) = executor(64);
            let fixture = tempfile::tempdir().expect("the cancellation fixture must exist");
            let sentinel = fixture.path().join("admitted.pid");
            let release = fixture.path().join("release");
            let mut child = request(
                "sh",
                &[
                    "-c",
                    concat!(
                        "printf '%s' \"$$\" > \"${SENTINEL}.tmp\"; ",
                        "mv \"${SENTINEL}.tmp\" \"$SENTINEL\"; ",
                        "while [ ! -e \"$RELEASE\" ]; do sleep 0.01; done"
                    ),
                ],
            );
            child.directory = fixture.path().to_path_buf();
            child.environment = vec![
                (
                    "SENTINEL".to_owned(),
                    sentinel.to_string_lossy().into_owned(),
                ),
                ("RELEASE".to_owned(), release.to_string_lossy().into_owned()),
            ];
            let generated = executor.generated_request(
                child,
                RepositoryPath::parse("absent.json").expect("the absent path must parse"),
                limit(8),
            );
            let evidence = generated.clone();
            let cancellation = Cancellation::new();

            let (result, stopped) =
                cancel_admitted_generated(&executor, generated, &cancellation, &sentinel, &release);
            let outcome = result.expect("the absent generated leaf must still cancel");

            let ChildExecution::Cancelled(cancelled) = outcome else {
                panic!("the admitted child must retain cancellation");
            };
            assert!(stopped, "the admitted child must be stopped before return");
            assert_eq!(cancelled.request(), &evidence);
            assert!(cancelled.child().is_some());
            assert!(cancelled.partial().is_none());
            assert!(cancelled.partial_reader().is_none());
            assert_eq!(cancelled.aggregate_used_bytes(), 0);
            assert_eq!(executor.used_bytes(), 0);
            assert!(!evidence.output().path().exists());
            assert!(!release.exists());
        }

        #[test]
        fn completed_cancellable_child_retains_missing_artifact_refusal() {
            let (directory, _root, executor) = executor(64);
            let generated =
                generated_request(&executor, directory.path(), "true", "missing.json", 8);

            let error = executor
                .execute_generated_cancellable(generated, &Cancellation::new())
                .expect_err("the completed child must still provide its generated artifact");

            assert!(matches!(error, Error::GeneratedArtifact { .. }));
            assert_eq!(executor.used_bytes(), 0);
        }

        #[test]
        fn cancellation_preserves_local_limit_refusal_without_a_charge() {
            let (directory, _root, executor) = executor(64);
            let fixture = tempfile::tempdir().expect("the cancellation fixture must exist");
            let sentinel = fixture.path().join("admitted.pid");
            let release = fixture.path().join("release");
            let output = directory.path().join("crossing.json");
            let mut child = request(
                "sh",
                &[
                    "-c",
                    concat!(
                        "umask 077; printf partial > \"$OUTPUT\"; ",
                        "printf '%s' \"$$\" > \"${SENTINEL}.tmp\"; ",
                        "mv \"${SENTINEL}.tmp\" \"$SENTINEL\"; ",
                        "while [ ! -e \"$RELEASE\" ]; do sleep 0.01; done"
                    ),
                ],
            );
            child.directory = fixture.path().to_path_buf();
            child.environment = vec![
                ("OUTPUT".to_owned(), output.to_string_lossy().into_owned()),
                (
                    "SENTINEL".to_owned(),
                    sentinel.to_string_lossy().into_owned(),
                ),
                ("RELEASE".to_owned(), release.to_string_lossy().into_owned()),
            ];
            let generated = executor.generated_request(
                child,
                RepositoryPath::parse("crossing.json").expect("the crossing path must parse"),
                limit(6),
            );
            let evidence = generated.clone();
            let cancellation = Cancellation::new();

            let (result, stopped) =
                cancel_admitted_generated(&executor, generated, &cancellation, &sentinel, &release);
            let failure = generated_failure(
                result.expect_err("the cancelled local crossing must remain a refusal"),
            );

            assert!(stopped, "the crossing child must be stopped before refusal");
            assert_eq!(failure.request(), &evidence);
            assert_eq!(
                failure.cause(),
                &ArtifactCause::Limit {
                    limit: 6,
                    observed: Some(7),
                }
            );
            assert_eq!(
                failure.child().observation,
                super::super::captured_observation(
                    evidence.child(),
                    Capture::empty(),
                    Capture::empty(),
                )
            );
            assert_eq!(executor.used_bytes(), 0);
            assert_eq!(
                fs::read(output).expect("the residue must remain"),
                b"partial"
            );
            assert!(!release.exists());
        }

        #[test]
        fn cancellation_refunds_an_aggregate_crossing_after_prior_charge() {
            let (directory, _root, executor) = executor(6);
            let prior = executor.request(
                request("printf", &["used"]),
                RepositoryPath::parse("prior.bin").expect("the prior path must parse"),
                limit(4),
            );
            executor
                .execute_artifact(&prior)
                .expect("the prior exact charge must succeed");
            let fixture = tempfile::tempdir().expect("the cancellation fixture must exist");
            let sentinel = fixture.path().join("admitted.pid");
            let release = fixture.path().join("release");
            let output = directory.path().join("crossing.json");
            let mut child = request(
                "sh",
                &[
                    "-c",
                    concat!(
                        "umask 077; printf 567 > \"$OUTPUT\"; ",
                        "printf '%s' \"$$\" > \"${SENTINEL}.tmp\"; ",
                        "mv \"${SENTINEL}.tmp\" \"$SENTINEL\"; ",
                        "while [ ! -e \"$RELEASE\" ]; do sleep 0.01; done"
                    ),
                ],
            );
            child.directory = fixture.path().to_path_buf();
            child.environment = vec![
                ("OUTPUT".to_owned(), output.to_string_lossy().into_owned()),
                (
                    "SENTINEL".to_owned(),
                    sentinel.to_string_lossy().into_owned(),
                ),
                ("RELEASE".to_owned(), release.to_string_lossy().into_owned()),
            ];
            let generated = executor.generated_request(
                child,
                RepositoryPath::parse("crossing.json").expect("the crossing path must parse"),
                limit(3),
            );
            let evidence = generated.clone();
            let cancellation = Cancellation::new();

            let (result, stopped) =
                cancel_admitted_generated(&executor, generated, &cancellation, &sentinel, &release);
            let failure = generated_failure(
                result.expect_err("the cancelled aggregate crossing must remain a refusal"),
            );

            assert!(stopped, "the crossing child must be stopped before refusal");
            assert_eq!(failure.request(), &evidence);
            assert_eq!(
                failure.cause(),
                &ArtifactCause::AggregateLimit {
                    limit: 6,
                    observed: Some(7),
                }
            );
            assert_eq!(
                failure.child().observation,
                super::super::captured_observation(
                    evidence.child(),
                    Capture::empty(),
                    Capture::empty(),
                )
            );
            assert_eq!(executor.used_bytes(), 4);
            assert_eq!(fs::read(output).expect("the residue must remain"), b"567");
            assert!(!release.exists());
        }

        #[test]
        fn binds_injected_started_cancellation_to_exact_private_authority() {
            let (directory, root, executor) = executor(64);
            let cancellation = Cancellation::new();
            cancellation.request();
            let request = generated_request(&executor, directory.path(), "true", "exact.json", 8);
            let partial = PartialArtifact::new(request.output().clone(), 2);
            let child = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            };

            let evidence = GeneratedArtifactCancellation::started_and_reaped(
                request,
                child.clone(),
                Some(partial.clone()),
                2,
                2,
                &cancellation,
            )
            .expect("the exact injected cancellation must bind");
            let reopened = ProcessArtifactExecutor::new(root, limit(64))
                .expect("the physical root must reopen with a fresh token");

            assert_eq!(evidence.child(), Some(&child));
            assert_eq!(evidence.partial(), Some(&partial));
            assert_eq!(evidence.aggregate_used_bytes(), 2);
            assert!(evidence.belongs_to(&executor));
            assert!(!evidence.belongs_to(&reopened));
        }

        #[test]
        fn refuses_injected_started_cancellation_authority_mismatches() {
            let (directory, root, executor) = executor(64);
            let foreign_executor = ProcessArtifactExecutor::new(root, limit(64))
                .expect("the foreign executor must reopen the physical root");
            let cancellation = Cancellation::new();
            cancellation.request();
            let child = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            };
            let request = |path| generated_request(&executor, directory.path(), "true", path, 8);

            let unexpected_path = request("unexpected.json").output().clone();
            let path_mismatch = GeneratedArtifactCancellation::started_and_reaped(
                request("expected.json"),
                child.clone(),
                Some(PartialArtifact::new(unexpected_path, 2)),
                2,
                2,
                &cancellation,
            );
            let total_mismatch_request = request("total-mismatch.json");
            let total_mismatch = GeneratedArtifactCancellation::started_and_reaped(
                total_mismatch_request.clone(),
                child.clone(),
                Some(PartialArtifact::new(
                    total_mismatch_request.output().clone(),
                    2,
                )),
                1,
                2,
                &cancellation,
            );
            let charge_mismatch_request = request("charge-mismatch.json");
            let charge_mismatch = GeneratedArtifactCancellation::started_and_reaped(
                charge_mismatch_request.clone(),
                child.clone(),
                Some(PartialArtifact::new(
                    charge_mismatch_request.output().clone(),
                    2,
                )),
                2,
                1,
                &cancellation,
            );
            let foreign_partial = generated_request(
                &foreign_executor,
                directory.path(),
                "true",
                "foreign-pair.json",
                8,
            );
            let foreign_pair = GeneratedArtifactCancellation::started_and_reaped(
                request("foreign-pair.json"),
                child.clone(),
                Some(PartialArtifact::new(foreign_partial.output().clone(), 2)),
                2,
                2,
                &cancellation,
            );
            let no_cancellation = Cancellation::new();
            let unrequested = GeneratedArtifactCancellation::started_and_reaped(
                request("unrequested.json"),
                child,
                None,
                0,
                0,
                &no_cancellation,
            );

            assert!(path_mismatch.is_none());
            assert!(total_mismatch.is_none());
            assert!(charge_mismatch.is_none());
            assert!(foreign_pair.is_none());
            assert!(unrequested.is_none());
        }

        #[test]
        fn refuses_foreign_and_stale_cancellable_generated_requests() {
            let (directory, root, first) = executor(64);
            let second = ProcessArtifactExecutor::new(root.clone(), limit(64))
                .expect("the same physical root must reopen");
            let foreign = generated_request(
                &first,
                directory.path(),
                "printf started > sentinel",
                "foreign-cancelled.json",
                8,
            );
            let stale = generated_request(
                &first,
                directory.path(),
                "printf started > sentinel",
                "stale-cancelled.json",
                8,
            );
            let cancellation = Cancellation::new();
            cancellation.request();

            let foreign_error = second
                .execute_generated_cancellable(foreign, &cancellation)
                .expect_err("a foreign request must refuse before spawn");
            drop(first);
            let reopened = ProcessArtifactExecutor::new(root, limit(64))
                .expect("a stale root must reopen with a fresh token");
            let stale_error = reopened
                .execute_generated_cancellable(stale, &cancellation)
                .expect_err("a stale request must refuse before spawn");

            assert!(matches!(
                generated_setup(foreign_error).1,
                ArtifactCause::ForeignRoot { .. }
            ));
            assert!(matches!(
                generated_setup(stale_error).1,
                ArtifactCause::ForeignRoot { .. }
            ));
            assert!(!directory.path().join("sentinel").exists());
            assert_eq!(second.used_bytes(), 0);
            assert_eq!(reopened.used_bytes(), 0);
        }

        #[test]
        fn refuses_a_revalidated_cancellable_root_before_admission() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                "printf started > sentinel",
                "cancelled.json",
                8,
            );
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("the root mode must widen");

            let error = executor
                .execute_generated_cancellable(generated, &Cancellation::new())
                .expect_err("the widened root must refuse before admission");

            assert!(matches!(
                generated_setup(error).1,
                ArtifactCause::WrongMode { .. }
            ));
            assert!(!directory.path().join("sentinel").exists());
            assert_eq!(executor.used_bytes(), 0);
        }

        #[test]
        fn refuses_cancellable_parent_and_leaf_setup_before_spawn() {
            let (directory, _root, executor) = executor(64);
            fs::write(directory.path().join("blocked"), b"not a directory")
                .expect("the blocking file must exist");
            let blocked = generated_request(
                &executor,
                directory.path(),
                "printf started > sentinel",
                "blocked/output.json",
                8,
            );

            let blocked_error = executor
                .execute_generated_cancellable(blocked, &Cancellation::new())
                .expect_err("the blocking parent must refuse setup");

            assert!(matches!(
                generated_setup(blocked_error).1,
                ArtifactCause::NotDirectory { .. }
            ));

            let existing = generated_request(
                &executor,
                directory.path(),
                "printf started > sentinel",
                "existing.json",
                8,
            );
            fs::write(existing.output().path(), b"existing")
                .expect("the existing leaf must be writable");

            let existing_error = executor
                .execute_generated_cancellable(existing, &Cancellation::new())
                .expect_err("the existing leaf must refuse setup");

            assert!(matches!(
                generated_setup(existing_error).1,
                ArtifactCause::Existing { .. }
            ));
            assert!(!directory.path().join("sentinel").exists());
            assert_eq!(executor.used_bytes(), 0);
        }

        #[test]
        fn refuses_a_foreign_request_before_starting_its_child() {
            let (directory, root, first) = executor(64);
            let second = ProcessArtifactExecutor::new(root, limit(64))
                .expect("the second executor must reopen the root");
            let generated = generated_request(
                &first,
                directory.path(),
                "printf started > sentinel; umask 077; printf data > foreign.json",
                "foreign.json",
                8,
            );
            let evidence = generated.clone();

            let error = second
                .execute_generated(generated)
                .expect_err("the foreign request must refuse before spawn");
            let (refused, cause) = generated_setup(error);

            assert_eq!(refused, evidence);
            assert!(matches!(cause, ArtifactCause::ForeignRoot { .. }));
            assert!(!directory.path().join("sentinel").exists());
            assert_eq!(second.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn refuses_a_stale_request_before_starting_its_child() {
            let (directory, root, first) = executor(64);
            let generated = generated_request(
                &first,
                directory.path(),
                "printf started > sentinel; umask 077; printf data > stale.json",
                "stale.json",
                8,
            );
            drop(first);
            let reopened = ProcessArtifactExecutor::new(root, limit(64))
                .expect("the reopened executor must bind a fresh root token");

            let error = reopened
                .execute_generated(generated)
                .expect_err("the stale request must refuse before spawn");
            let (_refused, cause) = generated_setup(error);

            assert!(matches!(cause, ArtifactCause::ForeignRoot { .. }));
            assert!(!directory.path().join("sentinel").exists());
            assert_eq!(reopened.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn refuses_every_repeated_clone_before_a_second_spawn() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                concat!(
                    "printf x >> runs; umask 077; ",
                    "printf complete > repeated.json"
                ),
                "repeated.json",
                8,
            );
            let repeated = generated.clone();
            let evidence = repeated.clone();
            let first = executor
                .execute_generated(generated)
                .expect("the first request consumption must succeed");

            let error = executor
                .execute_generated(repeated)
                .expect_err("the repeated clone must refuse before spawn");
            let display = error.to_string();
            let class = error.class();
            let source = error.source().map(ToString::to_string);
            let (refused, cause) = generated_setup(error);

            assert_eq!(first.artifact().total_bytes(), 8);
            assert_eq!(refused, evidence);
            assert_eq!(class, FailureClass::Tooling);
            assert_eq!(source, None);
            assert_eq!(
                display,
                format!(
                    "sh -c printf x >> runs; umask 077; printf complete > repeated.json could not prepare generated output at {}: generated artifact request for {} was already consumed",
                    directory.path().join("repeated.json").display(),
                    directory.path().join("repeated.json").display()
                )
            );
            assert_eq!(
                cause,
                ArtifactCause::ConsumedRequest {
                    path: directory.path().join("repeated.json")
                }
            );
            assert_eq!(
                fs::read(directory.path().join("runs")).expect("the run marker must exist"),
                b"x"
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 8);
        }

        #[test]
        fn refuses_a_parent_symlink_before_starting_its_child() {
            let (directory, _root, executor) = executor(64);
            let outside = tempfile::tempdir().expect("the outside root must exist");
            symlink(outside.path(), directory.path().join("linked"))
                .expect("the parent symlink must exist");
            let generated = generated_request(
                &executor,
                directory.path(),
                "printf started > sentinel",
                "linked/output.json",
                8,
            );

            let error = executor
                .execute_generated(generated)
                .expect_err("the parent symlink must refuse before spawn");
            let (_refused, cause) = generated_setup(error);

            assert_eq!(
                cause,
                ArtifactCause::Symlink {
                    path: directory.path().join("linked")
                }
            );
            assert!(!directory.path().join("sentinel").exists());
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn refuses_a_leaf_symlink_before_starting_its_child() {
            let (directory, _root, executor) = executor(64);
            let outside = tempfile::NamedTempFile::new().expect("the outside sentinel must exist");
            symlink(outside.path(), directory.path().join("output.json"))
                .expect("the leaf symlink must exist");
            let generated = generated_request(
                &executor,
                directory.path(),
                "printf started > sentinel",
                "output.json",
                8,
            );

            let error = executor
                .execute_generated(generated)
                .expect_err("the leaf symlink must refuse before spawn");
            let (_refused, cause) = generated_setup(error);

            assert_eq!(
                cause,
                ArtifactCause::Symlink {
                    path: directory.path().join("output.json")
                }
            );
            assert!(!directory.path().join("sentinel").exists());
            assert_eq!(
                fs::read(outside.path()).expect("the outside sentinel must remain readable"),
                b""
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        fn refuses_a_child_generated_leaf_symlink_without_following_it() {
            let (directory, _root, executor) = executor(64);
            let outside = tempfile::NamedTempFile::new().expect("the outside sentinel must exist");
            fs::write(outside.path(), b"outside").expect("the outside sentinel must be exact");
            let mut child = request("sh", &["-c", "ln -s \"$OUTSIDE\" generated.json"]);
            child.directory = directory.path().to_path_buf();
            child.environment.push((
                "OUTSIDE".to_owned(),
                outside.path().to_string_lossy().into_owned(),
            ));
            let generated = executor.generated_request(
                child,
                RepositoryPath::parse("generated.json").expect("the generated path must parse"),
                limit(8),
            );

            let error = executor
                .execute_generated(generated)
                .expect_err("the child-generated symlink must refuse after reap");
            let failure = generated_failure(error);

            assert_eq!(
                failure.cause(),
                &ArtifactCause::Symlink {
                    path: directory.path().join("generated.json")
                }
            );
            assert_eq!(failure.child().completion, Completion::Succeeded);
            assert_eq!(
                fs::read(outside.path()).expect("the outside sentinel must remain readable"),
                b"outside"
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        fn refuses_a_nonregular_generated_leaf_with_reaped_evidence() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                "mkdir -m 700 directory.json",
                "directory.json",
                8,
            );
            let evidence = generated.clone();

            let error = executor
                .execute_generated(generated)
                .expect_err("the directory leaf must refuse after reap");
            let failure = generated_failure(error);

            assert_eq!(failure.request(), &evidence);
            assert_eq!(failure.child().completion, Completion::Succeeded);
            assert_eq!(
                failure.cause(),
                &ArtifactCause::WrongType {
                    path: directory.path().join("directory.json"),
                    expected: "regular file",
                    actual: "directory"
                }
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        fn refuses_a_hard_linked_generated_leaf() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                concat!(
                    "umask 077; printf data > linked.json; ",
                    "ln linked.json alias.json"
                ),
                "linked.json",
                8,
            );

            let error = executor
                .execute_generated(generated)
                .expect_err("the hard-linked artifact must refuse");
            let failure = generated_failure(error);

            assert_eq!(
                failure.cause(),
                &ArtifactCause::WrongLinkCount {
                    path: directory.path().join("linked.json"),
                    expected: 1,
                    actual: 2
                }
            );
            assert_eq!(failure.child().completion, Completion::Succeeded);
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        fn refuses_a_generated_leaf_with_a_wider_mode() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                "umask 077; printf data > wide.json; chmod 0644 wide.json",
                "wide.json",
                8,
            );

            let error = executor
                .execute_generated(generated)
                .expect_err("the wider artifact mode must refuse");
            let failure = generated_failure(error);

            assert_eq!(
                failure.cause(),
                &ArtifactCause::WrongMode {
                    path: directory.path().join("wide.json"),
                    expected: 0o600,
                    actual: 0o644
                }
            );
            assert_eq!(failure.child().completion, Completion::Succeeded);
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        fn retains_reaped_evidence_when_the_generated_leaf_is_missing() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                "printf diagnostic",
                "missing.json",
                8,
            );
            let evidence = generated.clone();

            let error = executor
                .execute_generated(generated)
                .expect_err("the missing generated leaf must refuse after reap");
            let failure = generated_failure(error);

            assert_eq!(failure.request(), &evidence);
            assert_eq!(failure.child().completion, Completion::Succeeded);
            assert_eq!(
                failure.child().observation.stdout().retained(),
                "diagnostic"
            );
            assert!(matches!(failure.cause(), ArtifactCause::Io { .. }));
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn retains_nonzero_child_evidence_with_a_complete_artifact() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                "umask 077; printf failed > failed.json; exit 7",
                "failed.json",
                8,
            );

            let result = executor
                .execute_generated(generated)
                .expect("the complete artifact must retain a failed completion");
            let mut reader = result.artifact().reader();
            let mut bytes = Vec::new();
            copy(&mut reader, &mut bytes)
                .expect("the failed child's retained reader must remain exact");

            assert_eq!(
                result.child().completion,
                Completion::Failed {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(7).expect("the exit code must be non-zero")
                    }
                }
            );
            assert_eq!(result.artifact().total_bytes(), 6);
            assert_eq!(bytes, b"failed");
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 6);
        }

        #[test]
        fn accepts_the_exact_local_limit() {
            let (directory, _root, executor) = executor(8);
            let generated = generated_request(
                &executor,
                directory.path(),
                "umask 077; printf 1234 > exact-local.json",
                "exact-local.json",
                4,
            );

            let result = executor
                .execute_generated(generated)
                .expect("the exact local limit must pass");

            assert_eq!(result.artifact().total_bytes(), 4);
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 4);
        }

        fn refuses_the_first_byte_beyond_the_local_limit_without_charge() {
            let (directory, _root, executor) = executor(8);
            let generated = generated_request(
                &executor,
                directory.path(),
                "umask 077; printf 12345 > local-over.json",
                "local-over.json",
                4,
            );

            let error = executor
                .execute_generated(generated)
                .expect_err("the first byte beyond the local limit must refuse");
            let failure = generated_failure(error);

            assert_eq!(
                failure.cause(),
                &ArtifactCause::Limit {
                    limit: 4,
                    observed: Some(5)
                }
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn accumulates_exactly_to_the_shared_limit() {
            let (directory, _root, executor) = executor(6);
            let first = generated_request(
                &executor,
                directory.path(),
                "umask 077; printf 1234 > first.json",
                "first.json",
                4,
            );
            let second = generated_request(
                &executor,
                directory.path(),
                "umask 077; printf 56 > second.json",
                "second.json",
                2,
            );
            executor
                .execute_generated(first)
                .expect("the first artifact must consume four bytes");

            let result = executor
                .execute_generated(second)
                .expect("the exact aggregate limit must pass");

            assert_eq!(result.artifact().total_bytes(), 2);
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 6);
        }

        fn refuses_an_aggregate_crossing_without_mutating_prior_charge() {
            let (directory, _root, executor) = executor(6);
            let first = generated_request(
                &executor,
                directory.path(),
                "umask 077; printf 1234 > first.json",
                "first.json",
                4,
            );
            let second = generated_request(
                &executor,
                directory.path(),
                "umask 077; printf 567 > second.json",
                "second.json",
                3,
            );
            executor
                .execute_generated(first)
                .expect("the first artifact must consume four bytes");

            let error = executor
                .execute_generated(second)
                .expect_err("the aggregate crossing must refuse");
            let failure = generated_failure(error);

            assert_eq!(
                failure.cause(),
                &ArtifactCause::AggregateLimit {
                    limit: 6,
                    observed: Some(7)
                }
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 4);
        }

        #[expect(
            clippy::significant_drop_tightening,
            reason = "the drift seam intentionally retains its setup guard through finalization"
        )]
        fn refunds_a_reservation_when_size_drifts_between_checks() {
            let (directory, _root, executor) = executor(64);
            let generated =
                generated_request(&executor, directory.path(), "true", "size-drift.json", 8);
            let output = generated.output().clone();
            let prepared = executor
                .root
                .prepare_parent(&output)
                .expect("the generated parent must prepare");
            prepared
                .verify_generated_leaf_absent()
                .expect("the generated leaf must remain absent");
            let mut started = prepared.commit_started();
            fs::write(generated.output().path(), b"data")
                .expect("the initial generated artifact must exist");
            fs::set_permissions(generated.output().path(), fs::Permissions::from_mode(0o600))
                .expect("the initial generated artifact must be owner-only");
            let path = generated.output().path().to_path_buf();

            let error = finish_generated_artifact_with_transition(
                &mut started,
                generated.output(),
                generated.limit(),
                &executor.budget,
                Box::new(|_file| {
                    OpenOptions::new()
                        .append(true)
                        .open(&path)
                        .expect("the retained artifact must open for drift")
                        .write_all(b"x")
                        .expect("the retained artifact size must drift");
                }),
            )
            .expect_err("the changed descriptor size must refuse");
            drop(started);

            assert_eq!(
                error,
                ArtifactCause::SizeChanged {
                    path: directory.path().join("size-drift.json"),
                    expected: 4,
                    actual: 5
                }
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        #[expect(
            clippy::significant_drop_tightening,
            reason = "the drift seam intentionally retains its setup guard through finalization"
        )]
        fn refunds_a_reservation_when_the_retained_descriptor_is_substituted() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                "true",
                "identity-drift.json",
                8,
            );
            let output = generated.output().clone();
            let prepared = executor
                .root
                .prepare_parent(&output)
                .expect("the generated parent must prepare");
            prepared
                .verify_generated_leaf_absent()
                .expect("the generated leaf must remain absent");
            let mut started = prepared.commit_started();
            fs::write(generated.output().path(), b"data")
                .expect("the initial generated artifact must exist");
            fs::set_permissions(generated.output().path(), fs::Permissions::from_mode(0o600))
                .expect("the initial generated artifact must be owner-only");
            let replacement = directory.path().join("replacement.json");
            fs::write(&replacement, b"data").expect("the replacement artifact must exist");
            fs::set_permissions(&replacement, fs::Permissions::from_mode(0o600))
                .expect("the replacement artifact must be owner-only");

            let error = finish_generated_artifact_with_transition(
                &mut started,
                generated.output(),
                generated.limit(),
                &executor.budget,
                Box::new(|file| {
                    *file = File::open(&replacement)
                        .expect("the replacement descriptor must open for the test seam");
                }),
            )
            .expect_err("the substituted descriptor identity must refuse");
            drop(started);

            assert_eq!(
                error,
                ArtifactCause::IdentityChanged {
                    path: directory.path().join("identity-drift.json")
                }
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        pub(in crate::process) fn assert_generated_artifact_boundary_refusals(rotation: usize) {
            let mut assertions: [fn(); 14] = [
                refuses_a_missing_completed_child_parent,
                refuses_delegated_parent_revalidation_and_open_operations,
                propagates_delegated_parent_authority_refusals,
                retains_generated_leaf_open_operation_refusals,
                refuses_a_child_generated_leaf_symlink_without_following_it,
                refuses_a_nonregular_generated_leaf_with_reaped_evidence,
                refuses_a_hard_linked_generated_leaf,
                refuses_a_generated_leaf_with_a_wider_mode,
                retains_reaped_evidence_when_the_generated_leaf_is_missing,
                refuses_the_first_byte_beyond_the_local_limit_without_charge,
                refuses_an_aggregate_crossing_without_mutating_prior_charge,
                refunds_after_every_generated_finalization_operation_refusal,
                refunds_a_reservation_when_size_drifts_between_checks,
                refunds_a_reservation_when_the_retained_descriptor_is_substituted,
            ];
            let assertion_count = assertions.len();
            assert!(rotation < assertion_count);
            assertions.rotate_left(rotation);
            for assertion in assertions {
                assertion();
            }
        }

        #[test]
        fn retained_parent_authority_does_not_follow_a_lexical_replacement() {
            let (directory, _root, executor) = executor(64);
            let outside = tempfile::tempdir().expect("the outside root must exist");
            fs::write(outside.path().join("sentinel"), b"outside")
                .expect("the outside sentinel must exist");
            let mut child = request(
                "sh",
                &[
                    "-c",
                    concat!(
                        "mv parent \"$OUTSIDE/retained\"; ",
                        "mkdir -m 700 parent; umask 077; ",
                        "printf redirected > parent/output.json"
                    ),
                ],
            );
            child.directory = directory.path().to_path_buf();
            child.environment.push((
                "OUTSIDE".to_owned(),
                outside.path().to_string_lossy().into_owned(),
            ));
            let generated = executor.generated_request(
                child,
                RepositoryPath::parse("parent/output.json").expect("the generated path must parse"),
                limit(16),
            );

            let error = executor
                .execute_generated(generated)
                .expect_err("the replacement parent must not redirect retained authority");
            let failure = generated_failure(error);

            assert!(matches!(failure.cause(), ArtifactCause::Io { .. }));
            assert_eq!(failure.child().completion, Completion::Succeeded);
            assert_eq!(
                fs::read(directory.path().join("parent/output.json"))
                    .expect("the lexical replacement output must exist"),
                b"redirected"
            );
            assert_eq!(
                fs::read(outside.path().join("sentinel"))
                    .expect("the outside sentinel must remain readable"),
                b"outside"
            );
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn retained_reader_survives_lexical_leaf_replacement() {
            let (directory, _root, executor) = executor(64);
            let generated = generated_request(
                &executor,
                directory.path(),
                "umask 077; printf original > replace.json",
                "replace.json",
                8,
            );
            let result = executor
                .execute_generated(generated)
                .expect("the original generated artifact must reopen");
            fs::remove_file(result.artifact().path())
                .expect("the original lexical leaf must unlink");
            fs::write(result.artifact().path(), b"replaced")
                .expect("the replacement lexical leaf must exist");
            let mut reader = result.artifact().reader();
            let mut bytes = Vec::new();

            copy(&mut reader, &mut bytes)
                .expect("the retained original descriptor must remain readable");

            assert_eq!(bytes, b"original");
            assert_eq!(
                fs::read(result.artifact().path())
                    .expect("the replacement lexical leaf must remain readable"),
                b"replaced"
            );
            assert_eq!(result.artifact().total_bytes(), 8);
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 8);
        }
    }

    #[cfg(unix)]
    mod artifact_execution {
        use super::request;
        use crate::model::repository::{AbsolutePath, RepositoryPath};
        use crate::model::task::{Capture, FailedExit, MAX_CAPTURE_BYTES};
        use crate::process::{
            ArtifactCause, ArtifactExecutor as _, Cancellation, ChildExecution, Completion,
            DrainFailure, DrainMessage, DrainNotifier, DrainStream, DrainedArtifact, DrainedChild,
            Error, Executor as _, LifecycleFailure, ProcessArtifactExecutor, ReapedChild,
            RefusedArtifact, STREAM_FAIL_STOP_ENTERED, StreamFailure, StreamProgress,
            artifact_join, artifact_lifecycle_result, artifact_setup_result, capture_artifact,
            drain_artifact_capture, drain_artifact_capture_from, drain_capture, drain_owned_child,
            finish_artifact_child, wait_for_process_identity,
        };
        use core::num::{NonZeroU8, NonZeroU64};
        use core::panic::AssertUnwindSafe;
        use core::sync::atomic::Ordering;
        use core::time::Duration;
        use std::fs::{self, OpenOptions};
        use std::io::Cursor;
        use std::io::{self, Read, Seek, SeekFrom, Write as _, copy};
        use std::os::unix::fs::PermissionsExt as _;
        use std::panic::{catch_unwind, resume_unwind};
        use std::path::Path;
        use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
        use std::sync::mpsc;
        use std::thread;

        fn limit(value: u64) -> NonZeroU64 {
            NonZeroU64::new(value).expect("the artifact limit must be non-zero")
        }

        fn executor(
            aggregate_limit: u64,
        ) -> (tempfile::TempDir, AbsolutePath, ProcessArtifactExecutor) {
            let directory = tempfile::tempdir().expect("the owned root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root must be owner-only");
            let root = AbsolutePath::parse(
                directory
                    .path()
                    .to_str()
                    .expect("the owned root path must be UTF-8"),
            )
            .expect("the owned root must parse");
            let executor = ProcessArtifactExecutor::new(root.clone(), limit(aggregate_limit))
                .expect("the artifact executor root must open");
            (directory, root, executor)
        }

        fn artifact_request(
            executor: &ProcessArtifactExecutor,
            child: super::super::ChildRequest,
            path: &str,
            request_limit: u64,
        ) -> super::super::ArtifactRequest {
            executor.request(
                child,
                RepositoryPath::parse(path).expect("the artifact path must be canonical"),
                limit(request_limit),
            )
        }

        fn read(path: &Path) -> Vec<u8> {
            fs::read(path).expect("the artifact path must remain readable")
        }

        fn progress(written_bytes: u64, observed_bytes: u64) -> StreamProgress {
            StreamProgress {
                written_bytes,
                observed_bytes,
            }
        }

        fn reaped(recovery_failure: Option<LifecycleFailure>) -> ReapedChild {
            ReapedChild {
                status: Command::new("true")
                    .status()
                    .expect("the reaped-status witness must run"),
                recovery_failure,
            }
        }

        struct ScriptedArtifactReader {
            inner: Cursor<Vec<u8>>,
            seek_calls: u8,
            refuse_seek: u8,
        }

        #[expect(
            clippy::missing_trait_methods,
            reason = "the scripted artifact reader overrides only operations under test"
        )]
        impl Read for ScriptedArtifactReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.inner.read(buf)
            }
        }

        #[expect(
            clippy::missing_trait_methods,
            reason = "the scripted artifact reader overrides only operations under test"
        )]
        impl Seek for ScriptedArtifactReader {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                self.seek_calls = self.seek_calls.wrapping_add(1);
                if self.seek_calls == self.refuse_seek {
                    Err(io::Error::other("seek refused"))
                } else {
                    self.inner.seek(pos)
                }
            }
        }

        #[test]
        fn refuses_invalid_roots_and_preserves_ordinary_execution() {
            let directory = tempfile::tempdir().expect("the invalid root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("the invalid root must be group-readable");
            let invalid = AbsolutePath::parse(
                directory
                    .path()
                    .to_str()
                    .expect("the invalid root path must be UTF-8"),
            )
            .expect("the invalid root path must parse");
            let error = ProcessArtifactExecutor::new(invalid, limit(64))
                .expect_err("an unconfined root must refuse");

            let (_owned_directory, _root, executor) = executor(64);
            let result = executor
                .execute(&request("printf", &["ordinary"]))
                .expect("ordinary execution must remain available");

            assert!(matches!(error, ArtifactCause::WrongMode { .. }));
            assert_eq!(result.observation.stdout().retained(), "ordinary");
        }

        #[test]
        fn retains_initial_and_final_artifact_rewind_refusals() {
            let mut initial = ScriptedArtifactReader {
                inner: Cursor::new(b"bytes".to_vec()),
                seek_calls: 0,
                refuse_seek: 1,
            };
            let mut final_rewind = ScriptedArtifactReader {
                inner: Cursor::new(b"bytes".to_vec()),
                seek_calls: 0,
                refuse_seek: 2,
            };

            let initial_capture = capture_artifact(&mut initial, 5);
            let final_capture = capture_artifact(&mut final_rewind, 5);

            assert!(matches!(
                initial_capture.cause,
                Some(ArtifactCause::Io { .. })
            ));
            assert!(matches!(
                final_capture.cause,
                Some(ArtifactCause::Io { .. })
            ));
            assert_eq!(final_capture.capture.retained(), "bytes");
        }

        #[derive(Default)]
        struct DiagnosticThenError {
            read: bool,
        }

        #[expect(
            clippy::missing_trait_methods,
            reason = "the refusal witness overrides only the exercised read operation"
        )]
        impl Read for DiagnosticThenError {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.read {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stderr refused"));
                }
                self.read = true;
                buf.get_mut(..4)
                    .expect("the stderr buffer must hold the diagnostic")
                    .copy_from_slice(b"diag");
                Ok(4)
            }
        }

        #[derive(Default)]
        struct RecoveringDiagnostic {
            state: u8,
        }

        #[expect(
            clippy::missing_trait_methods,
            reason = "the recovery witness overrides only the exercised read operation"
        )]
        impl Read for RecoveringDiagnostic {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let state = self.state;
                self.state = self.state.wrapping_add(1);
                match state {
                    0 => {
                        buf.get_mut(..4)
                            .expect("the stderr buffer must hold the first diagnostic")
                            .copy_from_slice(b"diag");
                        Ok(4)
                    }
                    1 => Err(io::Error::new(io::ErrorKind::BrokenPipe, "stderr refused")),
                    2 => Err(io::Error::new(io::ErrorKind::Interrupted, "retry")),
                    3 => Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "later stderr refusal",
                    )),
                    4 => {
                        buf.get_mut(..4)
                            .expect("the stderr buffer must hold the tail diagnostic")
                            .copy_from_slice(b"tail");
                        Ok(4)
                    }
                    _ => Ok(0),
                }
            }
        }

        #[derive(Default)]
        struct OverReportingDiagnostic {
            read: bool,
        }

        #[expect(
            clippy::missing_trait_methods,
            reason = "the overreporting witness overrides only the exercised read operation"
        )]
        impl Read for OverReportingDiagnostic {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.read {
                    return Ok(0);
                }
                self.read = true;
                Ok(buf.len().wrapping_add(1))
            }
        }

        fn stderr_notifier() -> (DrainNotifier, mpsc::Receiver<DrainMessage>) {
            let (sender, receiver) = mpsc::channel();
            (DrainNotifier::new(DrainStream::Stderr, sender), receiver)
        }

        fn spinning_child(writes_stderr: bool) -> (Child, ChildStdout, ChildStderr) {
            let script = if writes_stderr {
                "exec yes >&2"
            } else {
                "exec yes"
            };
            let mut child = Command::new("sh")
                .args(["-c", script])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("the real spinning child must start");
            let stdout = child
                .stdout
                .take()
                .expect("the spinning child's stdout must be piped");
            let stderr = child
                .stderr
                .take()
                .expect("the spinning child's stderr must be piped");
            (child, stdout, stderr)
        }

        fn drain_with_panics(stdout_panics: bool, stderr_panics: bool) -> DrainedChild {
            let (mut child, stdout, stderr) = spinning_child(stderr_panics && !stdout_panics);
            let drained = drain_owned_child(
                &mut child,
                stdout,
                stderr,
                move |reader, _notifier| {
                    resume_worker_panic(stdout_panics, "stdout panic");
                    drain_capture(reader)
                },
                move |reader, _notifier| {
                    resume_worker_panic(stderr_panics, "stderr panic");
                    drain_capture(reader)
                },
            );
            assert_eq!(
                child
                    .try_wait()
                    .expect("the reaped spinning child must remain inspectable"),
                Some(drained.reaped.status)
            );
            drained
        }

        fn resume_worker_panic(panics: bool, payload: &'static str) {
            if panics {
                resume_unwind(Box::new(payload));
            }
        }

        #[test]
        fn retains_complete_output_and_bounded_dual_stream_evidence() {
            let directory = tempfile::tempdir().expect("the owned root must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root must be owner-only");
            let root = AbsolutePath::parse(
                directory
                    .path()
                    .to_str()
                    .expect("the owned root path must be UTF-8"),
            )
            .expect("the owned root must parse");
            let executor = ProcessArtifactExecutor::new(
                root.clone(),
                NonZeroU64::new(256 * 1024).expect("the aggregate limit must be non-zero"),
            )
            .expect("the artifact executor root must open");
            let relative = RepositoryPath::parse("complete.stdout")
                .expect("the artifact path must be canonical");
            let output = "x".repeat(MAX_CAPTURE_BYTES + 3);
            let child = request(
                "sh",
                &[
                    "-c",
                    "printf %s \"$1\"; printf %s \"$2\" >&2",
                    "artifact-child",
                    &output,
                    "diagnostic",
                ],
            );
            let request = executor.request(
                child,
                relative.clone(),
                NonZeroU64::new(128 * 1024).expect("the request limit must be non-zero"),
            );

            let result = executor
                .execute_artifact(&request)
                .expect("the complete artifact must fit both limits");
            let mut retained = result.stdout().reader();
            let mut bytes = Vec::new();
            copy(&mut retained, &mut bytes)
                .expect("the retained artifact must remain readable from byte zero");
            let output_bytes =
                u64::try_from(output.len()).expect("the bounded output length must fit in u64");
            let output_prefix = output
                .get(..MAX_CAPTURE_BYTES)
                .expect("the ASCII output must contain the diagnostic prefix");

            assert_eq!(bytes, output.as_bytes());
            assert_eq!(request.stdout().root(), &root);
            assert_eq!(request.stdout().relative(), &relative);
            assert_eq!(
                result.stdout().path(),
                directory.path().join("complete.stdout")
            );
            assert_eq!(result.stdout().total_bytes(), output_bytes);
            assert_eq!(result.child().completion, Completion::Succeeded);
            assert_eq!(
                result.child().observation.stdout(),
                &Capture::new(output_prefix, output_bytes)
                    .expect("the stdout diagnostic must remain bounded")
            );
            assert_eq!(
                result.child().observation.stderr(),
                &Capture::new("diagnostic", 10).expect("stderr must remain exact")
            );
            assert_eq!(
                fs::read_dir(directory.path())
                    .expect("the owned root must remain readable")
                    .count(),
                1
            );
        }

        #[test]
        fn cancels_an_admitted_artifact_with_exact_partial_evidence() {
            const ADMISSION_ATTEMPTS: usize = 1_000;
            const STOP_ATTEMPTS: usize = 100;

            let (_directory, _root, executor) = executor(64);
            let fixture = tempfile::tempdir().expect("the cancellation fixture must exist");
            let sentinel = fixture.path().join("admitted.pid");
            let release = fixture.path().join("release");
            let mut child = request(
                "sh",
                &[
                    "-c",
                    concat!(
                        "printf partial; ",
                        "printf '%s' \"$$\" > \"${SENTINEL}.tmp\"; ",
                        "mv \"${SENTINEL}.tmp\" \"$SENTINEL\"; ",
                        "while [ ! -e \"$RELEASE\" ]; do sleep 0.01; done"
                    ),
                ],
            );
            child.directory = fixture.path().to_path_buf();
            child.environment = vec![
                (
                    "SENTINEL".to_owned(),
                    sentinel.to_string_lossy().into_owned(),
                ),
                ("RELEASE".to_owned(), release.to_string_lossy().into_owned()),
            ];
            let request = artifact_request(&executor, child, "cancelled", 8);
            let cancellation = Cancellation::new();

            let (execution, stopped) = thread::scope(|scope| {
                let execution =
                    scope.spawn(|| executor.execute_artifact_cancellable(&request, &cancellation));
                let pid = wait_for_process_identity(&sentinel, &release, ADMISSION_ATTEMPTS)
                    .expect("the process identity wait must release or publish");
                cancellation.interrupt();
                let mut stopped = false;
                if let Some(process_id) = pid.as_deref() {
                    for _attempt in 0..STOP_ATTEMPTS {
                        let status = Command::new("kill")
                            .args(["-0", process_id])
                            .status()
                            .expect("the process observation must execute");
                        if !status.success() {
                            stopped = true;
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                if !stopped && pid.is_some() {
                    fs::write(&release, b"release")
                        .expect("the bounded Red escape must release natural completion");
                }
                let outcome = execution
                    .join()
                    .expect("the artifact execution worker must not panic");
                (outcome, stopped)
            });
            let outcome = execution.expect("artifact cancellation must not refuse");

            let ChildExecution::Cancelled(cancelled) = outcome else {
                panic!("the admitted artifact child must retain cancellation evidence");
            };
            assert!(stopped, "the admitted child must be stopped before return");
            assert_eq!(cancelled.request(), &request);
            assert!(cancelled.child().is_some());
            assert_eq!(
                cancelled
                    .partial()
                    .expect("an admitted streamed child must retain its leaf")
                    .total_bytes(),
                7
            );
            let mut reader = cancelled
                .partial_reader()
                .expect("an admitted streamed child must retain its descriptor");
            let mut bytes = Vec::new();
            copy(&mut reader, &mut bytes)
                .expect("the cancelled prefix reader must start at byte zero");
            assert_eq!(bytes, b"partial");
            assert_eq!(cancelled.aggregate_used_bytes(), 7);
            assert_eq!(executor.used_bytes(), 7);
            assert!(cancelled.belongs_to(&executor));
            assert!(!release.exists());
        }

        #[test]
        fn cancels_an_artifact_before_setup_without_mutating_budget() {
            let (directory, _root, executor) = executor(8);
            let request = artifact_request(&executor, request("printf", &["ignored"]), "early", 8);
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let outcome = executor
                .execute_artifact_cancellable(&request, &cancellation)
                .expect("pre-start cancellation must remain typed");

            let ChildExecution::Cancelled(cancelled) = outcome else {
                panic!("a closed admission must not execute its child");
            };
            assert_eq!(cancelled.request(), &request);
            assert!(cancelled.child().is_none());
            assert!(cancelled.partial().is_none());
            assert!(cancelled.partial_reader().is_none());
            assert_eq!(cancelled.aggregate_used_bytes(), 0);
            assert_eq!(executor.used_bytes(), 0);
            assert!(cancelled.belongs_to(&executor));
            assert!(!directory.path().join("early").exists());
        }

        #[test]
        fn refuses_a_foreign_root_before_cancellable_setup() {
            let (_directory, _root, owner) = executor(8);
            let (_foreign_directory, _foreign_root, foreign) = executor(8);
            let request = artifact_request(&foreign, request("printf", &["unused"]), "foreign", 8);

            let error = owner
                .execute_artifact_cancellable(&request, &Cancellation::new())
                .expect_err("a foreign root must refuse before admission");

            assert!(matches!(
                error,
                Error::ArtifactSetup {
                    cause: ArtifactCause::ForeignRoot { .. },
                    ..
                }
            ));
        }

        #[test]
        fn refuses_cancellable_setup_before_starting_the_child() {
            let (directory, _root, executor) = executor(8);
            let artifact = directory.path().join("existing-cancellable");
            fs::write(&artifact, b"original").expect("the existing artifact must be present");
            let request = artifact_request(
                &executor,
                request("printf", &["unused"]),
                "existing-cancellable",
                8,
            );

            let error = executor
                .execute_artifact_cancellable(&request, &Cancellation::new())
                .expect_err("an existing artifact must refuse cancellable setup");

            assert!(matches!(error, Error::ArtifactSetup { .. }));
            assert_eq!(read(&artifact), b"original");
            assert_eq!(executor.used_bytes(), 0);
        }

        #[test]
        fn retains_an_empty_artifact_when_cancellable_spawn_refuses() {
            let (_directory, _root, executor) = executor(8);
            let request = artifact_request(
                &executor,
                request("/definitely/missing/cancellable-artifact-child", &[]),
                "unstarted-cancellable",
                8,
            );

            let error = executor
                .execute_artifact_cancellable(&request, &Cancellation::new())
                .expect_err("a missing program must refuse cancellable spawn");

            assert!(matches!(error, Error::Spawn { .. }));
            assert_eq!(read(request.stdout().path()), b"");
            assert_eq!(executor.used_bytes(), 0);
        }

        #[test]
        fn binds_setup_and_lifecycle_refusals_to_their_requests() {
            let (_directory, _root, executor) = executor(8);
            let request = artifact_request(&executor, request("printf", &["unused"]), "bound", 8);
            let setup = artifact_setup_result::<()>(
                &request,
                Err(ArtifactCause::Io {
                    operation: "prepare injected artifact",
                    detail: "refused".to_owned(),
                }),
            )
            .expect_err("the setup refusal must bind its artifact request");
            let lifecycle = artifact_lifecycle_result::<()>(
                request.child(),
                Err(LifecycleFailure {
                    operation: "take injected pipes",
                    detail: "refused".to_owned(),
                }),
            )
            .expect_err("the lifecycle refusal must bind its child request");

            assert!(matches!(setup, Error::ArtifactSetup { .. }));
            assert!(matches!(lifecycle, Error::Lifecycle { .. }));
        }

        #[test]
        fn preserves_stream_refusal_over_the_cancellable_boundary() {
            let (_directory, _root, executor) = executor(8);
            let request = artifact_request(&executor, request("printf", &["12345"]), "limited", 4);
            let cancellation = Cancellation::new();

            let error = executor
                .execute_artifact_cancellable(&request, &cancellation)
                .expect_err("the first extra byte must retain the stream cause");

            let Error::ArtifactExecution { failure } = error else {
                panic!("the stream cause must not become cancellation: {error}");
            };
            assert_eq!(
                failure.cause(),
                &ArtifactCause::Limit {
                    limit: 4,
                    observed: Some(5),
                }
            );
            assert_eq!(failure.partial().total_bytes(), 4);
            assert_eq!(executor.used_bytes(), 4);
            assert!(!cancellation.requested());
        }

        #[test]
        fn accepts_exact_request_and_aggregate_limits() {
            let (directory, _root, executor) = executor(4);
            let request = artifact_request(&executor, request("printf", &["1234"]), "exact", 4);

            let result = executor
                .execute_artifact(&request)
                .expect("the exact request and aggregate limits must pass");

            assert_eq!(read(result.stdout().path()), b"1234");
            assert_eq!(result.stdout().total_bytes(), 4);
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 4);
            assert_eq!(
                fs::read_dir(directory.path())
                    .expect("the owned root must remain readable")
                    .count(),
                1
            );
        }

        #[test]
        fn retains_and_charges_the_prefix_before_the_first_extra_byte() {
            let (_directory, _root, executor) = executor(10);
            let request = artifact_request(
                &executor,
                request("sh", &["-c", "printf 123456789; while :; do :; done"]),
                "limited",
                4,
            );

            let error = executor
                .execute_artifact(&request)
                .expect_err("the first extra byte must refuse after retaining the prefix");

            let Error::ArtifactExecution { failure } = error else {
                panic!("unexpected artifact refusal: {error}");
            };
            assert_eq!(failure.request(), &request);
            assert_eq!(
                failure.cause(),
                &ArtifactCause::Limit {
                    limit: 4,
                    observed: Some(5),
                }
            );
            assert_eq!(failure.partial().total_bytes(), 4);
            assert_eq!(read(failure.partial().path()), b"1234");
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 4);
            assert_eq!(
                failure.child().observation.stdout(),
                &Capture::new("1234", 9)
                    .expect("every byte produced before the stop must be recorded")
            );
            assert!(matches!(
                failure.child().completion,
                Completion::Failed { .. }
            ));
        }

        #[test]
        fn refuses_an_aggregate_chunk_before_writing_or_mutating_the_budget() {
            let (_directory, _root, executor) = executor(6);
            let first = artifact_request(&executor, request("printf", &["1234"]), "first", 4);
            let second = artifact_request(&executor, request("printf", &["567"]), "second", 3);
            executor
                .execute_artifact(&first)
                .expect("the first artifact must consume four aggregate bytes");

            let error = executor
                .execute_artifact(&second)
                .expect_err("the whole refused chunk must stay outside the artifact");

            let Error::ArtifactExecution { failure } = error else {
                panic!("unexpected aggregate refusal: {error}");
            };
            assert_eq!(
                failure.cause(),
                &ArtifactCause::AggregateLimit {
                    limit: 6,
                    observed: Some(7),
                }
            );
            assert_eq!(failure.partial().total_bytes(), 0);
            assert_eq!(read(failure.partial().path()), b"");
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 4);
            assert_eq!(
                failure.child().observation.stdout(),
                &Capture::new("", 3).expect("the child-local observed total must remain exact")
            );
        }

        #[test]
        fn retains_complete_evidence_from_a_failed_child() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(
                &executor,
                request(
                    "sh",
                    &[
                        "-c",
                        "printf failed-output; printf failed-diagnostic >&2; exit 7",
                    ],
                ),
                "failed",
                64,
            );

            let result = executor
                .execute_artifact(&request)
                .expect("a reaped nonzero exit must retain complete evidence");

            assert_eq!(read(result.stdout().path()), b"failed-output");
            assert_eq!(
                result.child().completion,
                Completion::Failed {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(7).expect("seven is non-zero"),
                    },
                }
            );
            assert_eq!(
                result.child().observation.stderr(),
                &Capture::new("failed-diagnostic", 17).expect("stderr must remain exact")
            );
        }

        #[test]
        fn refuses_setup_before_starting_the_child() {
            let (directory, _root, executor) = executor(64);
            let artifact = directory.path().join("existing");
            let sentinel = directory.path().join("started");
            fs::write(&artifact, b"original").expect("the existing artifact must be present");
            let command = format!("printf started > {}", sentinel.display());
            let request =
                artifact_request(&executor, request("sh", &["-c", &command]), "existing", 64);

            let error = executor
                .execute_artifact(&request)
                .expect_err("an existing artifact must refuse before spawn");

            assert_eq!(
                error,
                Error::ArtifactSetup {
                    request: Box::new(request),
                    cause: ArtifactCause::Existing {
                        path: artifact.clone(),
                    },
                }
            );
            assert_eq!(read(&artifact), b"original");
            assert!(!sentinel.exists());
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn refuses_a_request_minted_by_another_live_root_instance() {
            let (directory, root, first) = executor(64);
            let second = ProcessArtifactExecutor::new(root, limit(64))
                .expect("the second root instance must open");
            let request = artifact_request(&first, request("printf", &["foreign"]), "foreign", 64);

            let error = second
                .execute_artifact(&request)
                .expect_err("a foreign root token must refuse before spawn");

            assert!(matches!(
                error,
                Error::ArtifactSetup {
                    cause: ArtifactCause::ForeignRoot { .. },
                    ..
                }
            ));
            assert!(!directory.path().join("foreign").exists());
            assert_eq!(second.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn refuses_a_request_minted_by_a_dropped_root_instance() {
            let (directory, root, first) = executor(64);
            let request = artifact_request(&first, request("printf", &["stale"]), "stale", 64);
            drop(first);
            let reopened = ProcessArtifactExecutor::new(root, limit(64))
                .expect("the same physical root must reopen");

            let error = reopened
                .execute_artifact(&request)
                .expect_err("the stale root token must refuse before spawn");

            assert!(matches!(
                error,
                Error::ArtifactSetup {
                    cause: ArtifactCause::ForeignRoot { .. },
                    ..
                }
            ));
            assert!(!directory.path().join("stale").exists());
            assert_eq!(reopened.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn retains_an_empty_artifact_when_spawn_refuses() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(
                &executor,
                request("/definitely/missing/artifact-child", &[]),
                "unstarted",
                64,
            );

            let error = executor
                .execute_artifact(&request)
                .expect_err("a missing program must refuse after create-new setup");

            assert!(matches!(error, Error::Spawn { .. }));
            assert_eq!(read(request.stdout().path()), b"");
            assert_eq!(executor.budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn drains_large_stderr_and_stdout_without_a_pipe_deadlock() {
            let (_directory, _root, executor) = executor(256 * 1024);
            let script = concat!(
                "i=0; while [ \"$i\" -lt 20000 ]; do printf eeee >&2; ",
                "i=$((i + 1)); done; ",
                "i=0; while [ \"$i\" -lt 20000 ]; do printf oooo; ",
                "i=$((i + 1)); done"
            );
            let request = artifact_request(
                &executor,
                request("sh", &["-c", script]),
                "dual-stream",
                128 * 1024,
            );

            let result = executor
                .execute_artifact(&request)
                .expect("both pipes must make progress concurrently");

            assert_eq!(result.stdout().total_bytes(), 80_000);
            assert_eq!(read(result.stdout().path()).len(), 80_000);
            assert_eq!(result.child().observation.stdout().total_bytes(), 80_000);
            assert_eq!(result.child().observation.stderr().total_bytes(), 80_000);
            assert!(result.child().observation.stdout().is_truncated());
            assert!(result.child().observation.stderr().is_truncated());
        }

        #[test]
        fn selects_stdout_stream_cause_before_every_later_failure() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(&executor, request("printf", &["1234"]), "order", 4);
            let mut file = executor
                .root
                .create_new(request.stdout())
                .expect("the descriptor-confined artifact must open");
            file.write_all(b"1234")
                .expect("the exact partial prefix must be retained");
            let drained = DrainedChild {
                stdout: Ok(Err(RefusedArtifact {
                    failure: StreamFailure {
                        cause: ArtifactCause::Limit {
                            limit: 4,
                            observed: Some(5),
                        },
                        progress: progress(4, 5),
                    },
                    file,
                })),
                stderr: Ok(Err(DrainFailure {
                    detail: "stderr refused".to_owned(),
                    partial: Capture::empty(),
                })),
                reaped: reaped(Some(LifecycleFailure {
                    operation: "reap child",
                    detail: "reap refused".to_owned(),
                })),
                lifecycle: Some(LifecycleFailure {
                    operation: "kill child",
                    detail: "kill refused".to_owned(),
                }),
            };

            let error = finish_artifact_child(&request, drained)
                .expect_err("stdout must remain the deterministic primary cause");

            let Error::ArtifactExecution { failure } = error else {
                panic!("unexpected ordered refusal: {error}");
            };
            assert_eq!(
                failure.cause(),
                &ArtifactCause::Limit {
                    limit: 4,
                    observed: Some(5),
                }
            );
            assert_eq!(failure.partial().total_bytes(), 4);
        }

        #[test]
        fn selects_stderr_cause_before_lifecycle_and_status_failures() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(&executor, request("printf", &["1234"]), "stderr", 4);
            let mut file = executor
                .root
                .create_new(request.stdout())
                .expect("the descriptor-confined artifact must open");
            file.write_all(b"1234")
                .expect("the complete stdout must be retained");
            let drained = DrainedChild {
                stdout: Ok(Ok(DrainedArtifact {
                    progress: progress(4, 4),
                    file,
                })),
                stderr: Ok(Err(DrainFailure {
                    detail: "stderr refused".to_owned(),
                    partial: Capture::new("diag", 4).expect("the partial stderr must build"),
                })),
                reaped: reaped(Some(LifecycleFailure {
                    operation: "reap child",
                    detail: "reap refused".to_owned(),
                })),
                lifecycle: Some(LifecycleFailure {
                    operation: "kill child",
                    detail: "kill refused".to_owned(),
                }),
            };

            let error = finish_artifact_child(&request, drained)
                .expect_err("stderr must outrank lifecycle and status failures");

            let Error::ArtifactExecution { failure } = error else {
                panic!("unexpected ordered refusal: {error}");
            };
            assert_eq!(
                failure.cause(),
                &ArtifactCause::Io {
                    operation: "read stderr",
                    detail: "stderr refused".to_owned(),
                }
            );
            assert_eq!(failure.partial().total_bytes(), 4);
            assert_eq!(
                failure.child().observation.stderr(),
                &Capture::new("diag", 4).expect("the partial stderr must remain exact")
            );
        }

        #[test]
        fn selects_lifecycle_cause_before_reaped_status_failure() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(&executor, request("printf", &["1234"]), "lifecycle", 4);
            let mut file = executor
                .root
                .create_new(request.stdout())
                .expect("the descriptor-confined artifact must open");
            file.write_all(b"1234")
                .expect("the complete stdout must be retained");
            let drained = DrainedChild {
                stdout: Ok(Ok(DrainedArtifact {
                    progress: progress(4, 4),
                    file,
                })),
                stderr: Ok(Ok(Capture::empty())),
                reaped: reaped(Some(LifecycleFailure {
                    operation: "reap child",
                    detail: "reap refused".to_owned(),
                })),
                lifecycle: Some(LifecycleFailure {
                    operation: "kill child",
                    detail: "kill refused".to_owned(),
                }),
            };

            let error = finish_artifact_child(&request, drained)
                .expect_err("lifecycle must outrank the reaped-status failure");

            let Error::ArtifactExecution { failure } = error else {
                panic!("unexpected ordered refusal: {error}");
            };
            assert_eq!(
                failure.cause(),
                &ArtifactCause::Io {
                    operation: "kill child",
                    detail: "kill refused".to_owned(),
                }
            );
            assert_eq!(failure.partial().total_bytes(), 4);
        }

        #[test]
        fn retains_a_recovered_reap_failure_when_no_earlier_cause_exists() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(&executor, request("printf", &["1234"]), "status", 4);
            let mut file = executor
                .root
                .create_new(request.stdout())
                .expect("the descriptor-confined artifact must open");
            file.write_all(b"1234")
                .expect("the complete stdout must be retained");
            let drained = DrainedChild {
                stdout: Ok(Ok(DrainedArtifact {
                    progress: progress(4, 4),
                    file,
                })),
                stderr: Ok(Ok(Capture::empty())),
                reaped: reaped(Some(LifecycleFailure {
                    operation: "reap child",
                    detail: "reap refused".to_owned(),
                })),
                lifecycle: None,
            };

            let error = finish_artifact_child(&request, drained)
                .expect_err("the sole recovered reap failure must propagate");

            let Error::ArtifactExecution { failure } = error else {
                panic!("unexpected status refusal: {error}");
            };
            assert_eq!(
                failure.cause(),
                &ArtifactCause::Io {
                    operation: "reap child",
                    detail: "reap refused".to_owned(),
                }
            );
            assert_eq!(failure.partial().total_bytes(), 4);
        }

        #[test]
        fn preserves_known_stdout_total_when_the_artifact_read_refuses() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(&executor, request("printf", &["1234"]), "read", 4);
            let mut created = executor
                .root
                .create_new(request.stdout())
                .expect("the descriptor-confined artifact must open");
            created
                .write_all(b"1234")
                .expect("the written artifact must remain exact");
            drop(created);
            let file = OpenOptions::new()
                .write(true)
                .open(request.stdout().path())
                .expect("the write-only refusal witness must open");
            let drained = DrainedChild {
                stdout: Ok(Ok(DrainedArtifact {
                    progress: progress(4, 4),
                    file,
                })),
                stderr: Ok(Ok(Capture::empty())),
                reaped: reaped(None),
                lifecycle: None,
            };

            let error = finish_artifact_child(&request, drained)
                .expect_err("the diagnostic descriptor read must refuse");

            let Error::ArtifactExecution { failure } = error else {
                panic!("unexpected artifact read refusal: {error}");
            };
            assert!(matches!(
                failure.cause(),
                ArtifactCause::Io {
                    operation: "read artifact diagnostic",
                    ..
                }
            ));
            assert_eq!(failure.partial().total_bytes(), 4);
            assert_eq!(
                failure.child().observation.stdout(),
                &Capture::new("", 4).expect("the known stdout total must remain exact")
            );
        }

        #[test]
        fn preserves_partial_stderr_when_its_later_read_refuses() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(&executor, request("printf", &["1234"]), "stderr", 4);
            let mut file = executor
                .root
                .create_new(request.stdout())
                .expect("the descriptor-confined artifact must open");
            file.write_all(b"1234")
                .expect("the complete stdout must be retained");
            let stderr = drain_capture(&mut DiagnosticThenError::default())
                .expect_err("the second stderr read must refuse");
            let drained = DrainedChild {
                stdout: Ok(Ok(DrainedArtifact {
                    progress: progress(4, 4),
                    file,
                })),
                stderr: Ok(Err(stderr)),
                reaped: reaped(None),
                lifecycle: None,
            };

            let error = finish_artifact_child(&request, drained)
                .expect_err("the stderr read refusal must propagate");

            let Error::ArtifactExecution { failure } = error else {
                panic!("unexpected stderr read refusal: {error}");
            };
            assert_eq!(
                failure.child().observation.stderr(),
                &Capture::new("diag", 4).expect("the partial stderr must remain exact")
            );
        }

        #[test]
        fn recovers_a_stderr_refusal_and_counts_to_eof() {
            let (mut notifier, receiver) = stderr_notifier();

            let refusal =
                drain_artifact_capture(&mut RecoveringDiagnostic::default(), &mut notifier)
                    .expect_err("the first stderr refusal must remain after exact EOF counting");

            assert_eq!(refusal.detail, "stderr refused");
            assert_eq!(
                refusal.partial,
                Capture::new("diagtail", 8).expect("the recovered stderr must be exact")
            );
            assert_eq!(
                receiver.try_iter().collect::<Vec<_>>(),
                vec![DrainMessage::StopRequested(DrainStream::Stderr)]
            );
        }

        #[test]
        fn recovers_an_overreported_stderr_read_to_eof() {
            let (mut notifier, receiver) = stderr_notifier();

            let refusal =
                drain_artifact_capture(&mut OverReportingDiagnostic::default(), &mut notifier)
                    .expect_err("an overreported stderr read must remain after EOF");

            assert_eq!(
                refusal.detail,
                "the reader returned more bytes than its buffer holds"
            );
            assert_eq!(refusal.partial, Capture::empty());
            assert_eq!(
                receiver.try_iter().collect::<Vec<_>>(),
                vec![DrainMessage::StopRequested(DrainStream::Stderr)]
            );
        }

        #[test]
        fn fail_stops_an_unrepresentable_stderr_total() {
            STREAM_FAIL_STOP_ENTERED.store(false, Ordering::Release);
            drop(thread::spawn(|| {
                let (mut notifier, _receiver) = stderr_notifier();
                let mut input = Cursor::new(b"1");
                drop(drain_artifact_capture_from(
                    &mut input,
                    &mut notifier,
                    Vec::new(),
                    u64::MAX,
                ));
            }));

            while !STREAM_FAIL_STOP_ENTERED.load(Ordering::Acquire) {
                thread::yield_now();
            }
        }

        #[test]
        fn a_stdout_panic_stops_reaps_and_joins_a_real_blocked_sibling() {
            let drained = drain_with_panics(true, false);
            let DrainedChild { stdout, stderr, .. } = drained;

            let payload = catch_unwind(AssertUnwindSafe(|| drop(artifact_join(stdout))))
                .expect_err("the original stdout panic must remain");

            assert_eq!(payload.downcast_ref::<&str>(), Some(&"stdout panic"));
            artifact_join(stderr).expect("the real stderr sibling must join");
        }

        #[test]
        fn a_stderr_panic_stops_reaps_and_joins_a_real_blocked_sibling() {
            let drained = drain_with_panics(false, true);
            let DrainedChild { stdout, stderr, .. } = drained;

            artifact_join(stdout).expect("the real stdout sibling must join");
            let payload = catch_unwind(AssertUnwindSafe(|| drop(artifact_join(stderr))))
                .expect_err("the original stderr panic must remain");

            assert_eq!(payload.downcast_ref::<&str>(), Some(&"stderr panic"));
        }

        #[test]
        fn both_real_worker_panics_are_joined_with_stdout_ordered_first() {
            let drained = drain_with_panics(true, true);
            let DrainedChild { stdout, stderr, .. } = drained;

            let stdout_payload = catch_unwind(AssertUnwindSafe(|| drop(artifact_join(stdout))))
                .expect_err("the original stdout panic must remain");
            let stderr_payload = catch_unwind(AssertUnwindSafe(|| drop(artifact_join(stderr))))
                .expect_err("the original stderr panic must remain");

            assert_eq!(stdout_payload.downcast_ref::<&str>(), Some(&"stdout panic"));
            assert_eq!(stderr_payload.downcast_ref::<&str>(), Some(&"stderr panic"));
        }

        #[test]
        fn resumes_a_stdout_drain_panic_after_reap_and_join() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(&executor, request("true", &[]), "panic", 4);
            let drained = DrainedChild {
                stdout: Err(Box::new("stdout panic")),
                stderr: Ok(Ok(Capture::empty())),
                reaped: reaped(None),
                lifecycle: None,
            };

            let payload = catch_unwind(AssertUnwindSafe(|| {
                drop(finish_artifact_child(&request, drained));
            }))
            .expect_err("the raw stdout panic must resume");

            assert_eq!(payload.downcast_ref::<&str>(), Some(&"stdout panic"));
        }

        #[test]
        fn resumes_a_stderr_drain_panic_after_reap_and_join() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(&executor, request("printf", &["1234"]), "panic", 4);
            let file = executor
                .root
                .create_new(request.stdout())
                .expect("the descriptor-confined artifact must open");
            let drained = DrainedChild {
                stdout: Ok(Ok(DrainedArtifact {
                    progress: progress(0, 0),
                    file,
                })),
                stderr: Err(Box::new("stderr panic")),
                reaped: reaped(None),
                lifecycle: None,
            };

            let payload = catch_unwind(AssertUnwindSafe(|| {
                drop(finish_artifact_child(&request, drained));
            }))
            .expect_err("the raw stderr panic must resume");

            assert_eq!(payload.downcast_ref::<&str>(), Some(&"stderr panic"));
        }

        #[test]
        fn resumes_stdout_before_stderr_when_both_drains_panic() {
            let (_directory, _root, executor) = executor(64);
            let request = artifact_request(&executor, request("true", &[]), "panic", 4);
            let drained = DrainedChild {
                stdout: Err(Box::new("stdout panic")),
                stderr: Err(Box::new("stderr panic")),
                reaped: reaped(None),
                lifecycle: None,
            };

            let payload = catch_unwind(AssertUnwindSafe(|| {
                drop(finish_artifact_child(&request, drained));
            }))
            .expect_err("stdout must remain the deterministic panic");

            assert_eq!(payload.downcast_ref::<&str>(), Some(&"stdout panic"));
        }
    }

    mod artifact_budget {
        use crate::process::{ArtifactBudget, ArtifactCause};
        use core::num::NonZeroU64;
        use core::sync::atomic::Ordering;
        use std::thread;

        fn budget(limit: u64, used: u64) -> ArtifactBudget {
            let budget = ArtifactBudget::new(
                NonZeroU64::new(limit).expect("the aggregate limit is non-zero"),
            );
            budget.used.store(used, Ordering::Relaxed);
            budget
        }

        #[test]
        fn reserves_through_the_exact_shared_limit() {
            let budget = budget(7, 4);

            let mut reservation = budget
                .reserve(3)
                .expect("the exact remaining budget must reserve");
            reservation.commit(3);
            drop(reservation);

            assert_eq!(budget.used.load(Ordering::Acquire), 7);
        }

        #[test]
        fn refuses_aggregate_overrun_without_changing_the_reservation() {
            let budget = budget(6, 4);

            let error = budget
                .reserve(3)
                .expect_err("the reservation must exceed the aggregate limit");

            assert_eq!(budget.used.load(Ordering::Acquire), 4);
            assert_eq!(
                error,
                ArtifactCause::AggregateLimit {
                    limit: 6,
                    observed: Some(7),
                }
            );
        }

        #[test]
        fn refuses_integer_overflow_without_changing_the_reservation() {
            let budget = budget(u64::MAX, u64::MAX);

            let error = budget
                .reserve(1)
                .expect_err("the reservation must overflow");

            assert_eq!(budget.used.load(Ordering::Acquire), u64::MAX);
            assert_eq!(
                error,
                ArtifactCause::AggregateLimit {
                    limit: u64::MAX,
                    observed: None,
                }
            );
        }

        #[test]
        fn concurrent_reservations_cannot_overcommit_the_shared_limit() {
            let budget = budget(8, 0);

            let results = thread::scope(|scope| {
                let handles = [(); 8].map(|()| {
                    scope.spawn(|| match budget.reserve(2) {
                        Ok(mut reservation) => {
                            reservation.commit(2);
                            Ok(())
                        }
                        Err(cause) => Err(cause),
                    })
                });
                handles
                    .into_iter()
                    .map(|handle| handle.join().expect("the reservation must join"))
                    .collect::<Vec<_>>()
            });

            assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 4);
            assert_eq!(results.iter().filter(|result| result.is_err()).count(), 4);
            assert_eq!(budget.used.load(Ordering::Acquire), 8);
        }
    }

    #[expect(
        clippy::missing_trait_methods,
        reason = "the stream witnesses keep the standard defaults outside each exercised operation"
    )]
    #[cfg(unix)]
    mod artifact_stream {
        use super::request;
        use crate::process::{
            ArtifactBudget, ArtifactCause, ArtifactRequest, DrainMessage, DrainNotifier,
            DrainStream, STREAM_FAIL_STOP_ENTERED, StreamFailure, StreamProgress, artifact_chunk,
            count_stream_tail, stream_artifact, stream_artifact_exact, stream_artifact_from,
            write_chunk,
        };
        use alloc::collections::VecDeque;
        use core::num::NonZeroU64;
        use core::sync::atomic::Ordering;
        use std::io::{self, Cursor, Read, Write};
        use std::sync::mpsc;
        use std::thread;

        struct RefusingReader;

        impl Read for RefusingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "read refused"))
            }
        }

        struct OversizedReader;

        impl Read for OversizedReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                Ok(buf
                    .len()
                    .checked_add(1)
                    .expect("the fixed test buffer length must increment"))
            }
        }

        struct OverReportingReader;

        #[expect(
            clippy::missing_trait_methods,
            reason = "the violating test double implements only the exercised read operation"
        )]
        impl Read for OverReportingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                Ok(buf.len().wrapping_add(1))
            }
        }

        #[derive(Default)]
        struct TailFaultReader {
            state: u8,
        }

        impl Read for TailFaultReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let state = self.state;
                self.state = self.state.wrapping_add(1);
                match state {
                    0 => Err(io::Error::new(io::ErrorKind::BrokenPipe, "primary refusal")),
                    1 => Ok(buf.len().wrapping_add(1)),
                    2 => Err(io::Error::new(io::ErrorKind::BrokenPipe, "tail refusal")),
                    _ => Ok(0),
                }
            }
        }

        #[derive(Default)]
        struct BytesThenError {
            read: bool,
        }

        impl Read for BytesThenError {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.read {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "read refused"));
                }
                self.read = true;
                buf.get_mut(..3)
                    .expect("the stream buffer holds three bytes")
                    .copy_from_slice(b"123");
                Ok(3)
            }
        }

        #[derive(Default)]
        struct ShortThenError {
            output: Vec<u8>,
            wrote: bool,
        }

        impl Write for ShortThenError {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.wrote {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "write refused"));
                }
                self.wrote = true;
                let length = 3.min(buf.len());
                self.output.extend_from_slice(
                    buf.get(..length)
                        .expect("the short write must fit its input"),
                );
                Ok(length)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct RefusingFlush {
            output: Vec<u8>,
        }

        impl Write for RefusingFlush {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.output.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "flush refused"))
            }
        }

        struct ZeroWriter;

        impl Write for ZeroWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Ok(0)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        struct OverReportingWriter;

        impl Write for OverReportingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                Ok(buf
                    .len()
                    .checked_add(1)
                    .expect("the fixed test buffer length must increment"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        enum ReadStep {
            Bytes(&'static [u8]),
            Error(io::ErrorKind, &'static str),
            Eof,
        }

        struct ScriptedReader {
            steps: VecDeque<ReadStep>,
        }

        impl ScriptedReader {
            fn new(steps: impl IntoIterator<Item = ReadStep>) -> Self {
                Self {
                    steps: steps.into_iter().collect(),
                }
            }
        }

        #[expect(
            clippy::missing_trait_methods,
            reason = "the scripted witness overrides only the exercised read operation"
        )]
        impl Read for ScriptedReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.steps.pop_front().unwrap_or(ReadStep::Eof) {
                    ReadStep::Bytes(bytes) => {
                        let output = buf
                            .get_mut(..bytes.len())
                            .expect("the scripted read must fit its offered buffer");
                        output.copy_from_slice(bytes);
                        Ok(bytes.len())
                    }
                    ReadStep::Error(kind, detail) => Err(io::Error::new(kind, detail)),
                    ReadStep::Eof => Ok(0),
                }
            }
        }

        fn notifier() -> (DrainNotifier, mpsc::Receiver<DrainMessage>) {
            let (sender, receiver) = mpsc::channel();
            (DrainNotifier::new(DrainStream::Stdout, sender), receiver)
        }

        fn assert_one_stop(receiver: &mpsc::Receiver<DrainMessage>) {
            assert_eq!(
                receiver.try_iter().collect::<Vec<_>>(),
                vec![DrainMessage::StopRequested(DrainStream::Stdout)]
            );
        }

        fn fixture(artifact_limit: u64, aggregate_limit: u64) -> (ArtifactRequest, ArtifactBudget) {
            let (_directory, path) = super::owned_path("list.json");
            let request = ArtifactRequest::new(
                request("cargo", &["mutants", "--list", "--json"]),
                path,
                NonZeroU64::new(artifact_limit).expect("the artifact limit is non-zero"),
            );
            let budget = ArtifactBudget::new(
                NonZeroU64::new(aggregate_limit).expect("the aggregate limit is non-zero"),
            );
            (request, budget)
        }

        fn progress(written_bytes: u64, observed_bytes: u64) -> StreamProgress {
            StreamProgress {
                written_bytes,
                observed_bytes,
            }
        }

        #[test]
        fn counts_the_unwritten_tail_after_a_request_limit_refusal() {
            let mut input = ScriptedReader::new([
                ReadStep::Bytes(b"12345"),
                ReadStep::Bytes(b"6789"),
                ReadStep::Eof,
            ]);
            let mut output = Vec::new();
            let (request, budget) = fixture(4, 16);
            let (mut notifier, receiver) = notifier();

            let error =
                stream_artifact_exact(&mut input, &mut output, &request, &budget, &mut notifier)
                    .expect_err("the first extra byte must retain an exact EOF total");
            let terminal: thread::Result<Result<(), ()>> = Ok(Err(()));
            notifier.finish(&terminal);

            assert_eq!(error.progress, progress(4, 9));
            assert_eq!(output, b"1234");
            assert_eq!(budget.used.load(Ordering::Acquire), 4);
            assert_one_stop(&receiver);
        }

        #[test]
        fn counts_the_unwritten_tail_after_an_aggregate_refusal() {
            let mut input = ScriptedReader::new([
                ReadStep::Bytes(b"567"),
                ReadStep::Bytes(b"89"),
                ReadStep::Eof,
            ]);
            let mut output = Vec::new();
            let (request, budget) = fixture(16, 6);
            budget.used.store(4, Ordering::Release);
            let (mut notifier, receiver) = notifier();

            let error =
                stream_artifact_exact(&mut input, &mut output, &request, &budget, &mut notifier)
                    .expect_err("the refused aggregate chunk must not stop EOF counting");

            assert_eq!(
                error.cause,
                ArtifactCause::AggregateLimit {
                    limit: 6,
                    observed: Some(7),
                }
            );
            assert_eq!(error.progress, progress(0, 5));
            assert!(output.is_empty());
            assert_eq!(budget.used.load(Ordering::Acquire), 4);
            assert_one_stop(&receiver);
        }

        #[test]
        fn counts_the_tail_after_a_partial_writer_refusal() {
            let mut input = ScriptedReader::new([
                ReadStep::Bytes(b"12345"),
                ReadStep::Bytes(b"67"),
                ReadStep::Eof,
            ]);
            let mut writer = ShortThenError::default();
            let (request, budget) = fixture(16, 16);
            let (mut notifier, receiver) = notifier();

            let error =
                stream_artifact_exact(&mut input, &mut writer, &request, &budget, &mut notifier)
                    .expect_err("the writer refusal must retain the later observed tail");

            assert_eq!(error.progress, progress(3, 7));
            assert_eq!(writer.output, b"123");
            assert_eq!(budget.used.load(Ordering::Acquire), 3);
            assert_one_stop(&receiver);
        }

        #[test]
        fn recovers_a_read_refusal_and_counts_to_eof() {
            let mut input = ScriptedReader::new([
                ReadStep::Error(io::ErrorKind::BrokenPipe, "read refused"),
                ReadStep::Error(io::ErrorKind::Interrupted, "retry"),
                ReadStep::Bytes(b"123"),
                ReadStep::Eof,
            ]);
            let mut output = Vec::new();
            let (request, budget) = fixture(16, 16);
            let (mut notifier, receiver) = notifier();

            let error =
                stream_artifact_exact(&mut input, &mut output, &request, &budget, &mut notifier)
                    .expect_err("the first read refusal must remain primary after recovery");

            assert_eq!(
                error.cause,
                ArtifactCause::Io {
                    operation: "read",
                    detail: "read refused".to_owned(),
                }
            );
            assert_eq!(error.progress, progress(0, 3));
            assert!(output.is_empty());
            assert_eq!(budget.used.load(Ordering::Acquire), 0);
            assert_one_stop(&receiver);
        }

        #[test]
        fn retries_an_initial_interrupted_read_without_requesting_stop() {
            let mut input = ScriptedReader::new([
                ReadStep::Error(io::ErrorKind::Interrupted, "retry"),
                ReadStep::Bytes(b"123"),
                ReadStep::Eof,
            ]);
            let mut output = Vec::new();
            let (request, budget) = fixture(16, 16);
            let (mut notifier, receiver) = notifier();

            let result =
                stream_artifact_exact(&mut input, &mut output, &request, &budget, &mut notifier)
                    .expect("an interrupted read must retry transparently");

            assert_eq!(result, progress(3, 3));
            assert_eq!(output, b"123");
            assert_eq!(budget.used.load(Ordering::Acquire), 3);
            assert!(receiver.try_iter().next().is_none());
        }

        #[test]
        fn counts_the_tail_after_a_zero_writer_refusal() {
            let mut input = ScriptedReader::new([
                ReadStep::Bytes(b"123"),
                ReadStep::Bytes(b"45"),
                ReadStep::Eof,
            ]);
            let mut writer = ZeroWriter;
            let (request, budget) = fixture(16, 16);
            let (mut notifier, receiver) = notifier();

            let error =
                stream_artifact_exact(&mut input, &mut writer, &request, &budget, &mut notifier)
                    .expect_err("a zero write must not stop exact EOF counting");

            assert_eq!(error.progress, progress(0, 5));
            assert_eq!(budget.used.load(Ordering::Acquire), 0);
            assert_one_stop(&receiver);
        }

        #[test]
        fn each_notifier_emits_exactly_one_terminal_notice() {
            let (completed_sender, receiver) = mpsc::channel();
            let mut completed = DrainNotifier::new(DrainStream::Stdout, completed_sender);
            let success: thread::Result<Result<(), ()>> = Ok(Ok(()));
            completed.finish(&success);
            completed.finish(&success);
            let (panic_sender, panic_receiver) = mpsc::channel();
            let mut panicked = DrainNotifier::new(DrainStream::Stderr, panic_sender);
            let panic: thread::Result<Result<(), ()>> = Err(Box::new("panic"));
            panicked.finish(&panic);
            panicked.finish(&success);
            let (stopped_sender, stopped_receiver) = mpsc::channel();
            let mut stopped = DrainNotifier::new(DrainStream::Stdout, stopped_sender);
            stopped.stop_requested();
            stopped.stop_requested();

            assert_eq!(
                receiver.try_iter().collect::<Vec<_>>(),
                vec![DrainMessage::Completed(DrainStream::Stdout)]
            );
            assert_eq!(
                panic_receiver.try_iter().collect::<Vec<_>>(),
                vec![DrainMessage::Panicked(DrainStream::Stderr)]
            );
            assert_eq!(
                stopped_receiver.try_iter().collect::<Vec<_>>(),
                vec![DrainMessage::StopRequested(DrainStream::Stdout)]
            );
        }

        #[test]
        fn retains_observation_overflow_before_any_write() {
            let mut input = Cursor::new(b"1");
            let mut output = Vec::new();
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact_from(
                &mut input,
                &mut output,
                &request,
                &budget,
                progress(0, u64::MAX),
            )
            .expect_err("an unrepresentable observed total must refuse");

            assert_eq!(error.progress, progress(0, u64::MAX));
            assert_eq!(
                error.cause,
                ArtifactCause::Limit {
                    limit: 8,
                    observed: None,
                }
            );
            assert!(output.is_empty());
        }

        #[test]
        fn retries_overreported_and_refused_tail_reads_until_eof() {
            let mut input = TailFaultReader::default();
            let mut output = Vec::new();
            let (request, budget) = fixture(8, 8);
            let (mut notifier, receiver) = notifier();

            let error =
                stream_artifact_exact(&mut input, &mut output, &request, &budget, &mut notifier)
                    .expect_err("tail faults must retry after the primary refusal");

            assert_eq!(error.progress, StreamProgress::EMPTY);
            assert_one_stop(&receiver);

            let mut tail = TailFaultReader { state: 1 };
            let mut observed_bytes = 0;
            count_stream_tail(&mut tail, &mut observed_bytes);
            assert_eq!(tail.state, 4);
            assert_eq!(observed_bytes, 0);
        }

        #[test]
        fn fail_stops_an_unrepresentable_tail_total() {
            STREAM_FAIL_STOP_ENTERED.store(false, Ordering::Release);
            drop(thread::spawn(|| {
                let mut input = Cursor::new(b"1");
                let mut observed_bytes = u64::MAX;
                count_stream_tail(&mut input, &mut observed_bytes);
            }));

            while !STREAM_FAIL_STOP_ENTERED.load(Ordering::Acquire) {
                thread::yield_now();
            }
        }

        #[test]
        fn preserves_complete_exact_limit_output_above_diagnostic_capture() {
            let bytes = vec![b'x'; 96 * 1024];
            let mut output = Vec::new();
            let mut input = Cursor::new(&bytes);
            let (request, budget) = fixture(96 * 1024, 96 * 1024);

            let result = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect("the exact-limit artifact must fit");

            assert_eq!(result, progress(96 * 1024, 96 * 1024));
            assert_eq!(output, bytes);
            assert_eq!(budget.used.load(Ordering::Acquire), 96 * 1024);
        }

        #[test]
        fn falls_back_to_the_fixed_buffer_when_remaining_plus_one_overflows() {
            let mut output = Vec::new();
            let mut input = Cursor::new(b"123");
            let (request, budget) = fixture(u64::MAX, u64::MAX);

            let result = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect("the small artifact must fit both maximum limits");

            assert_eq!(result, progress(3, 3));
            assert_eq!(output, b"123");
            assert_eq!(budget.used.load(Ordering::Acquire), 3);
        }

        #[test]
        fn writes_every_permitted_byte_then_refuses_the_first_extra_byte() {
            let bytes = vec![b'x'; 16 * 1024 + 3];
            let mut output = Vec::new();
            let mut input = Cursor::new(&bytes);
            let (request, budget) = fixture(16 * 1024 + 2, 32 * 1024);

            let error = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect_err("the artifact must exceed its own limit");

            assert_eq!(
                error.cause,
                ArtifactCause::Limit {
                    limit: 16 * 1024 + 2,
                    observed: Some(16 * 1024 + 3),
                }
            );
            assert_eq!(error.progress, progress(16 * 1024 + 2, 16 * 1024 + 3));
            assert_eq!(output, vec![b'x'; 16 * 1024 + 2]);
            assert_eq!(budget.used.load(Ordering::Acquire), 16 * 1024 + 2);
        }

        #[test]
        fn refuses_an_aggregate_crossing_before_its_write() {
            let bytes = vec![b'x'; 16 * 1024 + 3];
            let mut output = Vec::new();
            let mut input = Cursor::new(&bytes);
            let (request, budget) = fixture(32 * 1024, 16 * 1024 + 2);

            let error = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect_err("the artifact must exceed the shared limit");

            assert_eq!(
                error.cause,
                ArtifactCause::AggregateLimit {
                    limit: 16 * 1024 + 2,
                    observed: Some(16 * 1024 + 3),
                }
            );
            assert_eq!(error.progress, progress(16 * 1024, 16 * 1024 + 3));
            assert_eq!(
                output,
                *bytes
                    .get(..16 * 1024)
                    .expect("the accepted aggregate prefix must exist")
            );
            assert_eq!(budget.used.load(Ordering::Acquire), 16 * 1024);
        }

        #[test]
        fn retains_zero_bytes_on_an_initial_read_refusal() {
            let mut output = Vec::new();
            let mut input = RefusingReader;
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect_err("the read must refuse");

            assert_eq!(
                error.cause,
                ArtifactCause::Io {
                    operation: "read",
                    detail: "read refused".to_owned(),
                }
            );
            assert_eq!(error.progress, progress(0, 0));
            assert!(output.is_empty());
            assert_eq!(budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn refuses_an_overreported_read_before_reserving_or_writing() {
            let mut input = OverReportingReader;
            let mut writer = ShortThenError::default();
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut writer, &request, &budget)
                .expect_err("an overreported read must refuse");

            assert_eq!(
                error,
                StreamFailure {
                    cause: ArtifactCause::Io {
                        operation: "read",
                        detail: "the reader returned more bytes than its offered buffer holds"
                            .to_owned(),
                    },
                    progress: progress(0, 0),
                }
            );
            assert!(!writer.wrote, "the writer must not receive a call");
            assert!(writer.output.is_empty());
            assert_eq!(budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn retains_partial_output_when_a_short_write_then_refuses() {
            let mut writer = ShortThenError::default();
            let mut input = Cursor::new(b"12345");
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut writer, &request, &budget)
                .expect_err("the second write must refuse");

            assert_eq!(writer.output, b"123");
            assert_eq!(budget.used.load(Ordering::Acquire), 3);
            assert_eq!(
                error.cause,
                ArtifactCause::Io {
                    operation: "write",
                    detail: "write refused".to_owned(),
                }
            );
            assert_eq!(error.progress, progress(3, 5));
        }

        #[test]
        fn retains_complete_output_on_a_flush_refusal() {
            let mut writer = RefusingFlush::default();
            let mut input = Cursor::new(b"123");
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut writer, &request, &budget)
                .expect_err("the flush must refuse");

            assert_eq!(writer.output, b"123");
            assert_eq!(budget.used.load(Ordering::Acquire), 3);
            assert_eq!(
                error.cause,
                ArtifactCause::Io {
                    operation: "flush",
                    detail: "flush refused".to_owned(),
                }
            );
            assert_eq!(error.progress, progress(3, 3));
        }

        #[test]
        fn retains_written_bytes_on_a_later_read_refusal() {
            let mut input = BytesThenError::default();
            let mut output = Vec::new();
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect_err("the second read must refuse");

            assert_eq!(output, b"123");
            assert_eq!(error.progress, progress(3, 3));
            assert_eq!(
                error.cause,
                ArtifactCause::Io {
                    operation: "read",
                    detail: "read refused".to_owned(),
                }
            );
        }

        #[test]
        fn refuses_a_zero_write_without_overstating_partial_bytes() {
            let mut input = Cursor::new(b"123");
            let mut writer = ZeroWriter;
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut writer, &request, &budget)
                .expect_err("a zero write must refuse");

            assert_eq!(error.progress, progress(0, 3));
            assert_eq!(budget.used.load(Ordering::Acquire), 0);
            assert_eq!(
                error.cause,
                ArtifactCause::Io {
                    operation: "write",
                    detail: "the writer accepted zero bytes".to_owned(),
                }
            );
        }

        #[test]
        fn refuses_an_overreported_write_without_counting_unwritten_bytes() {
            let mut input = Cursor::new(b"123");
            let mut writer = OverReportingWriter;
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut writer, &request, &budget)
                .expect_err("an overreported write must refuse");

            assert_eq!(error.progress, progress(0, 3));
            assert_eq!(budget.used.load(Ordering::Acquire), 0);
            assert_eq!(
                error.cause,
                ArtifactCause::Io {
                    operation: "write",
                    detail: "the writer reported more bytes than it received".to_owned(),
                }
            );
        }

        #[test]
        fn refuses_invalid_reader_lengths_with_owned_evidence() {
            let (request, _budget) = fixture(8, 8);
            let oversized: Vec<u8> = vec![0; usize::from(u16::MAX) + 1];

            let uncountable = artifact_chunk(
                &oversized,
                oversized.len(),
                request.limit().get(),
                StreamProgress::EMPTY,
            )
            .expect_err("a chunk wider than the stream counter must refuse");

            assert_eq!(uncountable.progress, StreamProgress::EMPTY);
            assert_eq!(
                uncountable.cause,
                ArtifactCause::Limit {
                    limit: 8,
                    observed: None,
                }
            );
        }

        #[test]
        fn refuses_an_artifact_total_overflow() {
            let mut input = Cursor::new(b"1");
            let mut output = Vec::new();
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact_from(
                &mut input,
                &mut output,
                &request,
                &budget,
                progress(u64::MAX, u64::MAX),
            )
            .expect_err("the exact artifact total must not overflow");

            assert_eq!(error.progress, progress(u64::MAX, u64::MAX));
            assert_eq!(
                error.cause,
                ArtifactCause::Limit {
                    limit: 8,
                    observed: Some(u64::MAX),
                }
            );
            assert!(output.is_empty());
            assert_eq!(budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn refuses_the_first_byte_after_an_already_complete_limit() {
            let mut input = Cursor::new(b"1");
            let mut output = Vec::new();
            let (request, budget) = fixture(8, 8);

            let error =
                stream_artifact_from(&mut input, &mut output, &request, &budget, progress(8, 8))
                    .expect_err("the first byte after the complete limit must refuse");

            assert_eq!(
                error,
                StreamFailure {
                    cause: ArtifactCause::Limit {
                        limit: 8,
                        observed: Some(9),
                    },
                    progress: progress(8, 9),
                }
            );
            assert!(output.is_empty());
            assert_eq!(budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn refuses_a_reader_length_outside_its_buffer() {
            let mut input = OversizedReader;
            let mut output = Vec::new();
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect_err("a reader length outside its buffer must refuse");

            assert_eq!(error.progress, StreamProgress::EMPTY);
            assert_eq!(
                error.cause,
                ArtifactCause::Io {
                    operation: "read",
                    detail: "the reader returned more bytes than its offered buffer holds"
                        .to_owned(),
                }
            );
            assert!(output.is_empty());
        }

        #[test]
        fn refuses_an_uncountable_successful_write() {
            let remaining: Vec<u8> = vec![0; usize::from(u16::MAX) + 1];
            let mut output = Vec::new();
            let (_request, budget) = fixture(u64::MAX, u64::MAX);
            let mut reservation = budget
                .reserve(u64::try_from(remaining.len()).expect("the fixture length must fit u64"))
                .expect("the fixture reservation must fit");
            let mut stream_progress = StreamProgress::EMPTY;

            let error = write_chunk(
                &mut output,
                &remaining,
                &mut stream_progress,
                &mut reservation,
            )
            .expect_err("a write wider than the stream counter must refuse");

            assert_eq!(output, remaining);
            assert_eq!(error.progress, StreamProgress::EMPTY);
            assert_eq!(
                error.cause,
                ArtifactCause::Limit {
                    limit: u64::MAX,
                    observed: None,
                }
            );
        }

        #[test]
        fn refuses_a_successful_write_that_overflows_the_total() {
            let mut output = Vec::new();
            let (_request, budget) = fixture(u64::MAX, u64::MAX);
            let mut reservation = budget.reserve(1).expect("one byte must reserve");
            let mut stream_progress = progress(u64::MAX, u64::MAX);

            let error = write_chunk(&mut output, b"1", &mut stream_progress, &mut reservation)
                .expect_err("the exact written byte total must not overflow");

            assert_eq!(output, b"1");
            assert_eq!(error.progress, progress(u64::MAX, u64::MAX));
            assert_eq!(
                error.cause,
                ArtifactCause::Limit {
                    limit: u64::MAX,
                    observed: None,
                }
            );
        }
    }

    mod class {
        use crate::failure::FailureClass;
        use crate::process::Error;

        #[test]
        fn reports_every_child_refusal_as_an_external_tool_failure() {
            let error = Error::ReadStdout {
                command: "probe".to_owned(),
                detail: "refused".to_owned(),
            };

            assert_eq!(error.class(), FailureClass::Tooling);
        }
    }

    #[cfg(unix)]
    mod error_source {
        use super::request;
        use crate::model::task;
        use crate::model::task::Observation;
        use crate::process::{
            ArtifactCause, ArtifactFailure, ArtifactRequest, ChildResult, Completion, Error,
            PartialArtifact,
        };
        use core::error::Error as _;
        use core::num::NonZeroU64;

        fn artifact_errors() -> [Error; 2] {
            let (_directory, path) = super::owned_path("list.json");
            let request = ArtifactRequest::new(
                request("cargo", &["mutants", "--list", "--json"]),
                path.clone(),
                NonZeroU64::new(16).expect("the limit is non-zero"),
            );
            let cause = ArtifactCause::Io {
                operation: "write",
                detail: "refused".to_owned(),
            };
            let failure = ArtifactFailure::new(
                request.clone(),
                cause.clone(),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
                PartialArtifact::new(path, 9),
            );

            [
                Error::ArtifactSetup {
                    request: Box::new(request),
                    cause,
                },
                Error::ArtifactExecution {
                    failure: Box::new(failure),
                },
            ]
        }

        #[test]
        fn exposes_the_typed_capture_refusal() {
            let error = Error::Capture {
                command: "probe".to_owned(),
                source: task::Error::CaptureShrank {
                    retained: 1,
                    total: 0,
                },
            };

            assert!(
                error.source().is_some(),
                "the typed source must remain available"
            );
        }

        #[test]
        fn leaves_a_rendered_operating_system_refusal_without_a_source() {
            let error = Error::ReadStderr {
                command: "probe".to_owned(),
                detail: "refused".to_owned(),
            };

            assert!(
                error.source().is_none(),
                "a rendered detail has no typed source"
            );
        }

        #[test]
        fn leaves_typed_artifact_refusals_without_a_nested_source() {
            assert!(
                artifact_errors()
                    .iter()
                    .all(|error| error.source().is_none())
            );
        }
    }

    /// The `ArtifactCause` contracts.
    pub(in crate::process) mod artifact_cause {
        /// The `fmt` trait contracts.
        pub(in crate::process) mod fmt {
            /// The `Display` contracts.
            pub(in crate::process) mod display {
                /// The `Display::fmt` contract.
                pub(in crate::process) mod fmt {
                    use crate::process::{ArtifactCause, ArtifactRollbackRefusal};

                    #[expect(
                        clippy::too_many_lines,
                        reason = "one table enumerates the closed ArtifactCause display contract"
                    )]
                    pub(in crate::process) fn assert_every_typed_artifact_cause() {
                        let path = "/owned/list.json";
                        let cases = vec![
                            (
                                ArtifactCause::Io {
                                    operation: "write",
                                    detail: "refused".to_owned(),
                                },
                                "write failed: refused".to_owned(),
                            ),
                            (
                                ArtifactCause::Limit {
                                    limit: 8,
                                    observed: Some(9),
                                },
                                "artifact limit 8 was exceeded at 9".to_owned(),
                            ),
                            (
                                ArtifactCause::Limit {
                                    limit: 8,
                                    observed: None,
                                },
                                "artifact limit 8 was exceeded at integer overflow".to_owned(),
                            ),
                            (
                                ArtifactCause::AggregateLimit {
                                    limit: 16,
                                    observed: Some(17),
                                },
                                "aggregate limit 16 was exceeded at 17".to_owned(),
                            ),
                            (
                                ArtifactCause::AggregateLimit {
                                    limit: 16,
                                    observed: None,
                                },
                                "aggregate limit 16 was exceeded at integer overflow".to_owned(),
                            ),
                            (
                                ArtifactCause::ConsumedRequest { path: path.into() },
                                format!("generated artifact request for {path} was already consumed"),
                            ),
                            (
                                ArtifactCause::Symlink { path: path.into() },
                                format!("path component {path} is a symbolic link"),
                            ),
                            (
                                ArtifactCause::Existing { path: path.into() },
                                format!("artifact leaf {path} already exists"),
                            ),
                            (
                                ArtifactCause::NotDirectory { path: path.into() },
                                format!("path component {path} is not a directory"),
                            ),
                            (
                                ArtifactCause::UnownedParent { path: path.into() },
                                format!("path component {path} is not owned by this invocation"),
                            ),
                            (
                                ArtifactCause::WrongType {
                                    path: path.into(),
                                    expected: "regular file",
                                    actual: "directory",
                                },
                                format!(
                                    "path component {path} must be regular file, not directory"
                                ),
                            ),
                            (
                                ArtifactCause::WrongOwner {
                                    path: path.into(),
                                    expected: 1000,
                                    actual: 1001,
                                },
                                format!("path component {path} must be owned by 1000, not 1001"),
                            ),
                            (
                                ArtifactCause::WrongMode {
                                    path: path.into(),
                                    expected: 0o600,
                                    actual: 0o644,
                                },
                                format!("path component {path} must have mode 0o600, not 0o644"),
                            ),
                            (
                                ArtifactCause::WrongLinkCount {
                                    path: path.into(),
                                    expected: 1,
                                    actual: 2,
                                },
                                format!("path component {path} must have 1 link, not 2"),
                            ),
                            (
                                ArtifactCause::MissingCloseOnExec { path: path.into() },
                                format!("artifact descriptor for {path} must be close-on-exec"),
                            ),
                            (
                                ArtifactCause::ForeignRoot {
                                    expected: "/owned".into(),
                                    actual: "/foreign".into(),
                                },
                                "artifact root /foreign differs from creator root /owned".to_owned(),
                            ),
                            (
                                ArtifactCause::IdentityChanged { path: path.into() },
                                format!("path component {path} changed filesystem identity"),
                            ),
                            (
                                ArtifactCause::SizeChanged {
                                    path: path.into(),
                                    expected: 8,
                                    actual: 9,
                                },
                                format!("artifact {path} changed size from 8 to 9"),
                            ),
                            (
                                ArtifactCause::UnsupportedPlatform { operation: "open" },
                                "open requires Unix descriptor confinement".to_owned(),
                            ),
                            (
                                ArtifactCause::Rollback {
                                    primary: Box::new(ArtifactCause::Io {
                                        operation: "setup",
                                        detail: "refused".to_owned(),
                                    }),
                                    first_refusal: ArtifactRollbackRefusal {
                                        operation: "remove created artifact parent",
                                        path: "/owned/lists".into(),
                                        detail: "directory not empty".to_owned(),
                                    },
                                    additional_refusals: vec![ArtifactRollbackRefusal {
                                        operation: "remove created artifact leaf",
                                        path: path.into(),
                                        detail: "permission denied".to_owned(),
                                    }],
                                },
                                "setup failed: refused; 2 descriptor-relative rollback operation(s) refused"
                                    .to_owned(),
                            ),
                        ];

                        for (cause, expected) in cases {
                            assert_eq!(cause.to_string(), expected);
                        }
                    }

                    #[test]
                    fn renders_every_typed_artifact_cause() {
                        assert_every_typed_artifact_cause();
                    }
                }
            }
        }
    }

    mod error_display {
        use super::request;
        use crate::model::task;
        use crate::model::task::Observation;
        use crate::process::{
            ArtifactCause, ArtifactFailure, ArtifactRequest, ArtifactRollbackRefusal, ChildResult,
            Completion, Error, PartialArtifact,
        };
        use core::num::NonZeroU64;

        #[test]
        fn renders_a_capture_refusal() {
            let error = Error::Capture {
                command: "probe".to_owned(),
                source: task::Error::CaptureShrank {
                    retained: 1,
                    total: 0,
                },
            };

            assert_eq!(
                error.to_string(),
                "probe produced unrecordable output: a capture retained 1 bytes but claims a total of 0"
            );
        }

        #[test]
        fn renders_a_standard_output_read_refusal() {
            let error = Error::ReadStdout {
                command: "probe".to_owned(),
                detail: "refused".to_owned(),
            };

            assert_eq!(error.to_string(), "probe stdout could not be read: refused");
        }

        #[test]
        fn renders_a_standard_error_read_refusal() {
            let error = Error::ReadStderr {
                command: "probe".to_owned(),
                detail: "refused".to_owned(),
            };

            assert_eq!(error.to_string(), "probe stderr could not be read: refused");
        }

        #[test]
        fn renders_a_lifecycle_refusal() {
            let error = Error::Lifecycle {
                command: "probe".to_owned(),
                operation: "reap child",
                detail: "refused".to_owned(),
            };

            assert_eq!(error.to_string(), "probe could not reap child: refused");
        }

        #[test]
        fn renders_artifact_io_limit_and_path_causes() {
            let cases = [
                (
                    ArtifactCause::Io {
                        operation: "write",
                        detail: "refused".to_owned(),
                    },
                    "write failed: refused",
                ),
                (
                    ArtifactCause::Limit {
                        limit: 16,
                        observed: Some(17),
                    },
                    "artifact limit 16 was exceeded at 17",
                ),
                (
                    ArtifactCause::Limit {
                        limit: 16,
                        observed: None,
                    },
                    "artifact limit 16 was exceeded at integer overflow",
                ),
                (
                    ArtifactCause::AggregateLimit {
                        limit: 32,
                        observed: Some(33),
                    },
                    "aggregate limit 32 was exceeded at 33",
                ),
                (
                    ArtifactCause::AggregateLimit {
                        limit: 32,
                        observed: None,
                    },
                    "aggregate limit 32 was exceeded at integer overflow",
                ),
                (
                    ArtifactCause::Symlink {
                        path: "/owned/link".into(),
                    },
                    "path component /owned/link is a symbolic link",
                ),
                (
                    ArtifactCause::Existing {
                        path: "/owned/list.json".into(),
                    },
                    "artifact leaf /owned/list.json already exists",
                ),
                (
                    ArtifactCause::NotDirectory {
                        path: "/owned/lists".into(),
                    },
                    "path component /owned/lists is not a directory",
                ),
                (
                    ArtifactCause::UnownedParent {
                        path: "/owned/lists".into(),
                    },
                    "path component /owned/lists is not owned by this invocation",
                ),
            ];

            for (cause, expected) in cases {
                assert_eq!(cause.to_string(), expected);
            }
        }

        #[test]
        fn renders_artifact_authority_and_rollback_causes() {
            let cases = [
                (
                    ArtifactCause::WrongType {
                        path: "/owned/list.json".into(),
                        expected: "regular file",
                        actual: "directory",
                    },
                    "path component /owned/list.json must be regular file, not directory",
                ),
                (
                    ArtifactCause::WrongOwner {
                        path: "/owned".into(),
                        expected: 41,
                        actual: 42,
                    },
                    "path component /owned must be owned by 41, not 42",
                ),
                (
                    ArtifactCause::WrongMode {
                        path: "/owned".into(),
                        expected: 0o700,
                        actual: 0o755,
                    },
                    "path component /owned must have mode 0o700, not 0o755",
                ),
                (
                    ArtifactCause::WrongLinkCount {
                        path: "/owned/list.json".into(),
                        expected: 1,
                        actual: 2,
                    },
                    "path component /owned/list.json must have 1 link, not 2",
                ),
                (
                    ArtifactCause::MissingCloseOnExec {
                        path: "/owned/list.json".into(),
                    },
                    "artifact descriptor for /owned/list.json must be close-on-exec",
                ),
                (
                    ArtifactCause::ForeignRoot {
                        expected: "/owned".into(),
                        actual: "/foreign".into(),
                    },
                    "artifact root /foreign differs from creator root /owned",
                ),
                (
                    ArtifactCause::IdentityChanged {
                        path: "/owned/lists".into(),
                    },
                    "path component /owned/lists changed filesystem identity",
                ),
                (
                    ArtifactCause::SizeChanged {
                        path: "/owned/list.json".into(),
                        expected: 4,
                        actual: 5,
                    },
                    "artifact /owned/list.json changed size from 4 to 5",
                ),
                (
                    ArtifactCause::UnsupportedPlatform {
                        operation: "open artifact root",
                    },
                    "open artifact root requires Unix descriptor confinement",
                ),
                (
                    ArtifactCause::Rollback {
                        primary: Box::new(ArtifactCause::Io {
                            operation: "setup",
                            detail: "refused".to_owned(),
                        }),
                        first_refusal: ArtifactRollbackRefusal {
                            operation: "remove created artifact parent",
                            path: "/owned/lists".into(),
                            detail: "directory not empty".to_owned(),
                        },
                        additional_refusals: Vec::new(),
                    },
                    "setup failed: refused; 1 descriptor-relative rollback operation(s) refused",
                ),
            ];

            for (cause, expected) in cases {
                assert_eq!(cause.to_string(), expected);
            }
        }

        #[test]
        #[cfg(unix)]
        fn distinguishes_setup_from_reaped_execution_refusals() {
            let (directory, path) = super::owned_path("list.json");
            let rendered_path = directory.path().join("list.json");
            let request = ArtifactRequest::new(
                request("cargo", &["mutants", "--list", "--json"]),
                path.clone(),
                NonZeroU64::new(16).expect("the limit is non-zero"),
            );
            let cause = ArtifactCause::Io {
                operation: "write",
                detail: "refused".to_owned(),
            };
            let setup = Error::ArtifactSetup {
                request: Box::new(request.clone()),
                cause: cause.clone(),
            };
            let execution = Error::ArtifactExecution {
                failure: Box::new(ArtifactFailure::new(
                    request,
                    cause,
                    ChildResult {
                        completion: Completion::Succeeded,
                        observation: Observation::blank(),
                    },
                    PartialArtifact::new(path, 9),
                )),
            };

            assert_eq!(
                setup.to_string(),
                format!(
                    "cargo mutants --list --json could not prepare complete output at {}: write failed: refused",
                    rendered_path.display()
                )
            );
            assert_eq!(
                execution.to_string(),
                format!(
                    "cargo mutants --list --json left 9 partial bytes at {}: write failed: refused",
                    rendered_path.display()
                )
            );
        }
    }

    mod execute {
        #![expect(
            clippy::missing_trait_methods,
            reason = "the reader witnesses override only the operation exercised by the drain"
        )]
        #![expect(
            clippy::panic_in_result_fn,
            reason = "the panic witness proves scoped drain joining after a worker panic"
        )]

        use super::request;
        use crate::model::task::{Capture, FailedExit, MAX_CAPTURE_BYTES, Observation};
        #[cfg(unix)]
        use crate::process::Errno;
        use crate::process::{
            CHILD_FAIL_STOP_ENTERED, Cancellation, CancellationAdmission, CancellationCause,
            CancellationRegistrationToken, CancelledChild, ChildExecution, ChildLifecycle,
            ChildObservation, ChildRequest, ChildResolution, ChildResult, Completion, DrainFailure,
            DrainMessage, DrainStream, DrainedChild, Error, Executor, GeneratedChildState,
            LifecycleFailure, ObservedChildLifecycle, OrdinaryChildFailure, ProcessExecutor,
            ReapedChild, RegisteredCancellation, StdoutCapture, StopOnce, WAIT_RETRY_BACKOFF,
            WaitRefusal, child_observation, classify_wait_refusal, drain_capture,
            drain_capture_from, drain_capture_with_limit, drain_child, drain_started_owned_child,
            execute_cancellable, execute_started_captured_child, finish_child, flatten_drain_join,
            observe_child, process_child_pipes, reap_child, receive_owned_child,
            record_drain_terminal, record_lifecycle,
        };
        use alloc::collections::VecDeque;
        use alloc::sync::Arc;
        use core::convert::Infallible;
        use core::num::NonZeroU8;
        use core::panic::AssertUnwindSafe;
        use core::sync::atomic::Ordering;
        use std::env;
        use std::io::{self, Read};
        use std::panic::catch_unwind;
        use std::path::Path;
        use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
        use std::sync::mpsc;
        use std::thread;
        use std::time::Instant;
        use tempfile::tempdir;

        /// One executor deliberately using the public trait default.
        #[derive(Debug)]
        struct DefaultExecutor;

        impl Executor for DefaultExecutor {
            fn execute(&self, _request: &ChildRequest) -> Result<ChildResult, Error> {
                Ok(ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                })
            }
        }

        /// A reader that deterministically refuses its first read.
        struct RefusingReader;

        impl Read for RefusingReader {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "the read witness refused",
                ))
            }
        }

        /// A reader whose owned drain deterministically panics.
        struct PanickingReader;

        impl Read for PanickingReader {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                panic!("the read witness panicked")
            }
        }

        /// A reader that violates [`Read`]'s returned-length contract.
        struct OversizedReader;

        impl Read for OversizedReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                Ok(buf.len().wrapping_add(1))
            }
        }

        /// A reader that splits one payload into fixed maximum chunks.
        struct ChunkedReader {
            /// The unread payload.
            inner: io::Cursor<Vec<u8>>,
            /// The greatest returned chunk.
            limit: usize,
        }

        impl Read for ChunkedReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let end = self.limit.min(buf.len());
                let chunk = buf.get_mut(..end).expect("the limited chunk must fit");
                self.inner.read(chunk)
            }
        }

        /// One successful real exit status.
        fn success_status() -> ExitStatus {
            Command::new("true")
                .status()
                .expect("the status witness must run")
        }

        /// One fully successful drained child for refusal substitution.
        fn successful_drained_child() -> DrainedChild {
            let capture = Capture::new("", 0).expect("an empty capture must build");
            DrainedChild {
                stdout: Ok(Ok(capture.clone())),
                stderr: Ok(Ok(capture)),
                reaped: ReapedChild {
                    status: success_status(),
                    recovery_failure: None,
                },
                lifecycle: None,
            }
        }

        /// One real child with deterministic wait refusals before its real reap.
        struct InjectedWaitChild {
            /// The retained real child authority.
            child: Child,
            /// Refusals returned before delegating to the real wait.
            wait_errors: VecDeque<io::Error>,
            /// The exact number of wait attempts.
            wait_calls: usize,
            /// The exact number of termination attempts.
            kill_calls: usize,
        }

        impl InjectedWaitChild {
            /// Starts one long-running child with the requested wait refusals.
            fn sleeping(wait_errors: VecDeque<io::Error>) -> Self {
                Self {
                    child: Command::new("sleep")
                        .arg("30")
                        .spawn()
                        .expect("the real wait witness must start"),
                    wait_errors,
                    wait_calls: 0,
                    kill_calls: 0,
                }
            }
        }

        impl ChildLifecycle for InjectedWaitChild {
            fn wait_child(&mut self) -> io::Result<ExitStatus> {
                self.wait_calls = self.wait_calls.wrapping_add(1);
                match self.wait_errors.pop_front() {
                    Some(error) => Err(error),
                    None => self.child.wait(),
                }
            }

            fn kill_child(&mut self) -> io::Result<()> {
                self.kill_calls = self.kill_calls.wrapping_add(1);
                self.child.kill()
            }
        }

        /// One child-operation witness for the single-stop transition.
        struct StopWitness {
            /// The deterministic stop result.
            failure: Option<io::Error>,
            /// The exact number of termination attempts.
            kill_calls: usize,
        }

        impl ChildLifecycle for StopWitness {
            fn wait_child(&mut self) -> io::Result<ExitStatus> {
                panic!("the stop witness must not wait")
            }

            fn kill_child(&mut self) -> io::Result<()> {
                self.kill_calls = self.kill_calls.wrapping_add(1);
                self.failure.take().map_or(Ok(()), Err)
            }
        }

        /// One exact nonblocking observation in a controlled child race.
        enum ObservationStep {
            /// The child is still running.
            Running,
            /// The observation established no child status fact.
            Interrupted,
            /// The child has exited with this constructively reaped status.
            Reaped(ExitStatus),
        }

        /// One controlled owned child for cancellation winner proofs.
        struct ObservedWitness {
            /// Ordered status observations made by the parent lifecycle.
            observations: VecDeque<ObservationStep>,
            /// The deterministic result of the sole stop attempt.
            kill_result: Option<io::Result<()>>,
            /// The number of nonblocking status observations.
            try_wait_calls: usize,
            /// The number of termination attempts.
            kill_calls: usize,
        }

        impl ChildLifecycle for ObservedWitness {
            fn wait_child(&mut self) -> io::Result<ExitStatus> {
                panic!("the observation witness must complete through try_wait")
            }

            fn kill_child(&mut self) -> io::Result<()> {
                self.kill_calls = self.kill_calls.wrapping_add(1);
                self.kill_result.take().unwrap_or(Ok(()))
            }
        }

        impl ObservedChildLifecycle for ObservedWitness {
            fn try_wait_child(&mut self) -> io::Result<ChildObservation> {
                self.try_wait_calls = self.try_wait_calls.wrapping_add(1);
                Ok(match self.observations.pop_front() {
                    Some(ObservationStep::Running) => ChildObservation::Running,
                    Some(ObservationStep::Interrupted) => ChildObservation::Interrupted,
                    Some(ObservationStep::Reaped(status)) => {
                        ChildObservation::Reaped(ReapedChild {
                            status,
                            recovery_failure: None,
                        })
                    }
                    None => panic!("the observation witness ran out of exact states"),
                })
            }
        }

        /// One nonblocking observation refusal with a recoverable wait.
        struct RefusingObservedWitness {
            /// The sole nonblocking refusal.
            refusal: Option<io::Error>,
            /// The exact status returned by constructive reap.
            status: Option<ExitStatus>,
            /// The number of termination attempts.
            kill_calls: usize,
        }

        impl ChildLifecycle for RefusingObservedWitness {
            fn wait_child(&mut self) -> io::Result<ExitStatus> {
                self.status
                    .take()
                    .ok_or_else(|| io::Error::other("the status witness was consumed"))
            }

            fn kill_child(&mut self) -> io::Result<()> {
                self.kill_calls = self.kill_calls.wrapping_add(1);
                Ok(())
            }
        }

        impl ObservedChildLifecycle for RefusingObservedWitness {
            fn try_wait_child(&mut self) -> io::Result<ChildObservation> {
                Err(self
                    .refusal
                    .take()
                    .unwrap_or_else(|| io::Error::other("the refusal witness was consumed")))
            }
        }

        #[test]
        fn records_a_successful_child_with_its_output() {
            let executor = ProcessExecutor;

            let result = executor
                .execute(&request("echo", &["hello"]))
                .expect("the child must run");

            assert_eq!(result.completion, Completion::Succeeded);
            assert_eq!(result.observation.stdout().retained().trim_end(), "hello");
        }

        #[test]
        fn public_default_exposes_completed_and_cancelled_states() {
            let request = request("true", &[]);
            let available = Cancellation::new();
            let completed = DefaultExecutor
                .execute_cancellable(&request, &available)
                .expect("the default execution must complete");
            let cancelled = Cancellation::new();
            cancelled.request();
            let withheld = DefaultExecutor
                .execute_cancellable(&request, &cancelled)
                .expect("the default cancellation must complete");

            assert!(!completed.is_cancelled());
            assert!(completed.completed().is_some());
            assert!(withheld.is_cancelled());
            assert!(withheld.completed().is_none());
        }

        #[test]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the test must panic while holding the registration guard to poison it"
        )]
        fn poisoned_cancellation_registrations_fail_closed_and_notify() {
            let cancellation = Cancellation::new();
            let (sender, receiver) = mpsc::channel();
            let poisoned = catch_unwind(AssertUnwindSafe(|| {
                let mut registrations = cancellation
                    .registrations
                    .lock()
                    .expect("the registration lock must begin usable");
                registrations.push(RegisteredCancellation {
                    token: Arc::new(CancellationRegistrationToken),
                    sender,
                });
                panic!("poison the cancellation registration lock");
            }));

            cancellation.request();

            assert!(poisoned.is_err());
            assert!(cancellation.requested());
            assert_eq!(
                receiver
                    .recv()
                    .expect("the poisoned registration must be notified"),
                DrainMessage::CancellationRequested
            );
            assert!(cancellation.registrations().is_empty());
        }

        #[test]
        fn classifies_raw_nonblocking_child_observations() {
            assert!(matches!(
                child_observation(Ok(Some(success_status()))),
                Ok(ChildObservation::Reaped(_))
            ));
            assert!(matches!(
                child_observation(Ok(None)),
                Ok(ChildObservation::Running)
            ));
            assert!(matches!(
                child_observation(Err(io::Error::from(io::ErrorKind::Interrupted))),
                Ok(ChildObservation::Interrupted)
            ));
            assert!(child_observation(Err(io::Error::other("refused"))).is_err());
        }

        #[test]
        fn observes_interrupted_and_recoverable_child_refusals() {
            let mut interrupted = RefusingObservedWitness {
                refusal: Some(io::Error::from(io::ErrorKind::Interrupted)),
                status: Some(success_status()),
                kill_calls: 0,
            };
            let mut stop = StopOnce::Available;
            let mut lifecycle = None;

            let observation = observe_child(&mut interrupted, &mut stop, &mut lifecycle);

            assert!(matches!(observation, ChildObservation::Interrupted));
            assert!(lifecycle.is_none());
            assert_eq!(interrupted.kill_calls, 0);

            let mut recoverable = RefusingObservedWitness {
                refusal: Some(io::Error::other("injected")),
                status: Some(success_status()),
                kill_calls: 0,
            };
            let mut recover_stop = StopOnce::Available;
            let mut recover_lifecycle = None;

            let recovered =
                observe_child(&mut recoverable, &mut recover_stop, &mut recover_lifecycle);

            assert!(matches!(recovered, ChildObservation::Reaped(_)));
            assert_eq!(
                recover_lifecycle
                    .expect("the recoverable refusal must be retained")
                    .operation,
                "observe child completion"
            );
            assert_eq!(recoverable.kill_calls, 1);
        }

        #[cfg(unix)]
        #[test]
        fn fail_stops_an_irretrievable_nonblocking_observation() {
            CHILD_FAIL_STOP_ENTERED.store(false, Ordering::Release);
            drop(thread::spawn(|| {
                let mut child = RefusingObservedWitness {
                    refusal: Some(io::Error::from_raw_os_error(Errno::CHILD.raw_os_error())),
                    status: Some(success_status()),
                    kill_calls: 0,
                };
                let mut stop = StopOnce::Available;
                let mut lifecycle = None;
                let _observation = observe_child(&mut child, &mut stop, &mut lifecycle);
            }));

            while !CHILD_FAIL_STOP_ENTERED.load(Ordering::Acquire) {
                thread::yield_now();
            }
        }

        #[test]
        fn retains_an_owned_child_pipe_refusal() {
            let pipes: Result<(ChildStdout, ChildStderr), LifecycleFailure> =
                Err(LifecycleFailure {
                    operation: "take child stdout",
                    detail: "injected".to_owned(),
                });

            let error = process_child_pipes(&request("probe", &[]), pipes)
                .expect_err("missing owned pipes must refuse");

            assert!(matches!(error, Error::Lifecycle { .. }));
        }

        #[test]
        fn duplicate_drain_terminals_retain_one_lifecycle_refusal() {
            let mut stdout = false;
            let mut stderr = false;
            let mut lifecycle = None;

            record_drain_terminal(
                DrainStream::Stdout,
                &mut stdout,
                &mut stderr,
                &mut lifecycle,
            );
            record_drain_terminal(
                DrainStream::Stdout,
                &mut stdout,
                &mut stderr,
                &mut lifecycle,
            );

            assert!(stdout);
            assert!(!stderr);
            assert_eq!(
                lifecycle
                    .expect("a duplicate terminal must refuse")
                    .operation,
                "receive output drain"
            );
        }

        #[test]
        fn refuses_a_cancelled_child_before_start_without_fabricating_a_result() {
            let executor = ProcessExecutor;
            let directory = tempdir().expect("the pre-start witness must exist");
            let started = directory.path().join("started");
            let request = request(
                "sh",
                &[
                    "-c",
                    "printf started > \"$1\"",
                    "pre-start-witness",
                    &started.display().to_string(),
                ],
            );
            let cancellation = Cancellation::new();
            cancellation.request();

            let outcome = execute_cancellable(&executor, &request, &cancellation)
                .expect("pre-start cancellation must be an execution state");

            assert!(matches!(&outcome, ChildExecution::Cancelled(_)));
            let ChildExecution::Cancelled(cancelled) = outcome else {
                return;
            };
            assert_eq!(cancelled.request(), &request);
            assert!(cancelled.child().is_none());
            assert!(!started.exists(), "the refused child must never start");
        }

        #[test]
        fn cancels_an_admitted_real_child_after_constructive_reap() {
            let directory = tempdir().expect("the cancellation witness must exist");
            let admitted = directory.path().join("admitted");
            let arguments = [
                "-c".to_owned(),
                "printf admitted > \"$1\"; while :; do :; done".to_owned(),
                "cancellation-witness".to_owned(),
                admitted.display().to_string(),
            ];
            let request = ChildRequest {
                program: "sh".to_owned(),
                arguments: arguments.to_vec(),
                directory: directory.path().to_path_buf(),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };
            let cancellation = Cancellation::new();

            let outcome = thread::scope(|scope| {
                let execution = scope.spawn(|| {
                    execute_cancellable(&ProcessExecutor, &request, &cancellation)
                        .expect("the admitted child lifecycle must remain exact")
                });
                while !admitted.exists() {
                    thread::yield_now();
                }
                cancellation.request();
                execution
                    .join()
                    .expect("the admitted child lifecycle must join")
            });

            let ChildExecution::Cancelled(cancelled) = outcome else {
                panic!("an admitted child must not complete after cancellation")
            };
            assert_eq!(cancelled.request(), &request);
            let child = cancelled
                .child()
                .expect("started cancellation must retain the reaped child");
            assert!(matches!(child.completion, Completion::Failed { .. }));
            assert_eq!(
                child.observation,
                super::super::captured_observation(&request, Capture::empty(), Capture::empty(),)
            );
        }

        #[test]
        fn interrupts_an_admitted_real_child_with_a_typed_cause() {
            let directory = tempdir().expect("the interruption witness must exist");
            let admitted = directory.path().join("admitted");
            let request = ChildRequest {
                program: "sh".to_owned(),
                arguments: vec![
                    "-c".to_owned(),
                    "printf admitted > \"$1\"; while :; do :; done".to_owned(),
                    "interruption-witness".to_owned(),
                    admitted.display().to_string(),
                ],
                directory: directory.path().to_path_buf(),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };
            let cancellation = Cancellation::new();
            assert_eq!(cancellation.cause(), None);

            let outcome = thread::scope(|scope| {
                let execution = scope.spawn(|| {
                    execute_cancellable(&ProcessExecutor, &request, &cancellation)
                        .expect("the interrupted child lifecycle must remain exact")
                });
                while !admitted.exists() {
                    thread::yield_now();
                }
                cancellation.interrupt();
                execution.join().expect("the interrupted child must join")
            });

            assert_eq!(cancellation.cause(), Some(CancellationCause::Interrupt));
            let ChildExecution::Cancelled(cancelled) = outcome else {
                panic!("the admitted child must not complete after interruption")
            };
            assert_eq!(cancelled.request(), &request);
            assert!(cancelled.child().is_some());
        }

        #[test]
        fn cancels_a_child_that_closed_both_pipes_before_waiting() {
            let directory = tempdir().expect("the closed-pipe witness must exist");
            let admitted = directory.path().join("admitted");
            let request = ChildRequest {
                program: "sh".to_owned(),
                arguments: vec![
                    "-c".to_owned(),
                    "printf admitted > \"$1\"; exec 1>&- 2>&-; while :; do :; done".to_owned(),
                    "closed-pipe-witness".to_owned(),
                    admitted.display().to_string(),
                ],
                directory: directory.path().to_path_buf(),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };
            let cancellation = Cancellation::new();

            let outcome = thread::scope(|scope| {
                let execution = scope.spawn(|| {
                    execute_cancellable(&ProcessExecutor, &request, &cancellation)
                        .expect("closed pipes must retain the owned child")
                });
                while !admitted.exists() {
                    thread::yield_now();
                }
                cancellation.request();
                execution.join().expect("the stopped child must join")
            });

            let ChildExecution::Cancelled(cancelled) = outcome else {
                panic!("the admitted closed-pipe child must be cancelled")
            };
            assert_eq!(cancelled.request(), &request);
            let child = cancelled
                .child()
                .expect("started cancellation must retain the reaped child");
            assert!(matches!(child.completion, Completion::Failed { .. }));
            assert_eq!(
                child.observation,
                super::super::captured_observation(&request, Capture::empty(), Capture::empty(),)
            );
        }

        #[test]
        fn one_request_cancels_every_admitted_real_child() {
            let directory = tempdir().expect("the multiple-child witness must exist");
            let first_admitted = directory.path().join("first-admitted");
            let second_admitted = directory.path().join("second-admitted");
            let build_request = |admitted: &Path| ChildRequest {
                program: "sh".to_owned(),
                arguments: vec![
                    "-c".to_owned(),
                    "printf admitted > \"$1\"; while :; do :; done".to_owned(),
                    "multiple-child-witness".to_owned(),
                    admitted.display().to_string(),
                ],
                directory: directory.path().to_path_buf(),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };
            let first_request = build_request(&first_admitted);
            let second_request = build_request(&second_admitted);
            let cancellation = Cancellation::new();

            let outcomes = thread::scope(|scope| {
                let first = scope.spawn(|| {
                    execute_cancellable(&ProcessExecutor, &first_request, &cancellation)
                        .expect("the first child lifecycle must remain exact")
                });
                let second = scope.spawn(|| {
                    execute_cancellable(&ProcessExecutor, &second_request, &cancellation)
                        .expect("the second child lifecycle must remain exact")
                });
                while !first_admitted.exists() || !second_admitted.exists() {
                    thread::yield_now();
                }
                cancellation.request();
                (
                    first.join().expect("the first child must join"),
                    second.join().expect("the second child must join"),
                )
            });

            assert!(matches!(outcomes.0, ChildExecution::Cancelled(_)));
            assert!(matches!(outcomes.1, ChildExecution::Cancelled(_)));
            assert!(cancellation.registrations().is_empty());
        }

        #[test]
        fn cancellation_notifies_every_live_registration_exactly_once() {
            let cancellation = Cancellation::new();
            let (first_sender, first_receiver) = mpsc::channel();
            let (second_sender, second_receiver) = mpsc::channel();
            let first = cancellation
                .admit(first_sender, || Ok::<_, Infallible>(()))
                .expect("the first registration cannot fail");
            let second = cancellation
                .admit(second_sender, || Ok::<_, Infallible>(()))
                .expect("the second registration cannot fail");
            assert_eq!(cancellation.registrations().len(), 2);

            cancellation.request();
            cancellation.interrupt();
            cancellation.request();

            assert_eq!(
                first_receiver
                    .recv()
                    .expect("the first child must be notified"),
                DrainMessage::CancellationRequested
            );
            assert_eq!(
                second_receiver
                    .recv()
                    .expect("the second child must be notified"),
                DrainMessage::CancellationRequested
            );
            assert_eq!(
                first_receiver.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            );
            assert_eq!(
                second_receiver.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            );
            assert!(cancellation.registrations().is_empty());
            assert_eq!(cancellation.cause(), Some(CancellationCause::Interrupt));
            drop((first, second));
        }

        #[test]
        fn concurrent_fail_fast_and_interrupt_converge_without_renotifying() {
            let cancellation = Cancellation::new();
            let (sender, receiver) = mpsc::channel();
            let admission = cancellation
                .admit(sender, || Ok::<_, Infallible>(()))
                .expect("the registration cannot fail");

            thread::scope(|scope| {
                scope.spawn(|| cancellation.request());
                scope.spawn(|| cancellation.interrupt());
            });

            assert_eq!(cancellation.cause(), Some(CancellationCause::Interrupt));
            assert_eq!(
                receiver.recv().expect("the child must be notified"),
                DrainMessage::CancellationRequested
            );
            assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected));
            assert!(cancellation.registrations().is_empty());
            drop(admission);
        }

        #[test]
        fn registration_poison_fails_closed_without_a_public_cause() {
            let cancellation = Cancellation::new();
            let (sender, receiver) = mpsc::channel();
            let admission = cancellation
                .admit(sender, || Ok::<_, Infallible>(()))
                .expect("the registration cannot fail");

            super::super::materialize_cancellation_poison(&cancellation);
            super::super::materialize_cancellation_poison(&cancellation);

            assert!(cancellation.requested());
            assert_eq!(cancellation.cause(), None);
            assert_eq!(
                receiver.recv().expect("the child must be notified"),
                DrainMessage::CancellationRequested
            );
            assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected));
            assert!(cancellation.registrations().is_empty());
            drop(admission);
        }

        #[test]
        fn completed_registration_deregisters_without_later_notification() {
            let cancellation = Cancellation::new();
            let (sender, receiver) = mpsc::channel();
            let admission = cancellation
                .admit(sender, || Ok::<_, Infallible>(()))
                .expect("the registration cannot fail");
            assert!(matches!(admission, CancellationAdmission::Started { .. }));
            assert_eq!(cancellation.registrations().len(), 1);

            drop(admission);
            cancellation.request();

            assert!(cancellation.registrations().is_empty());
            assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        }

        #[test]
        fn preserves_spawn_refusal_after_registration_without_a_child_state() {
            let cancellation = Cancellation::new();
            let request = request("missing-cancellation-spawn-witness", &[]);

            let error = execute_cancellable(&ProcessExecutor, &request, &cancellation)
                .expect_err("spawn refusal must remain an ordinary error");

            let Error::Spawn { command, detail } = error else {
                panic!("spawn refusal changed class: {error}")
            };
            assert_eq!(command, request.rendered());
            assert!(!detail.is_empty());
            assert!(!cancellation.requested());
            assert!(cancellation.registrations().is_empty());
        }

        #[test]
        fn natural_status_observed_before_cancellation_acceptance_wins() {
            let status = success_status();
            let mut child = ObservedWitness {
                observations: VecDeque::from([ObservationStep::Reaped(status)]),
                kill_result: None,
                try_wait_calls: 0,
                kill_calls: 0,
            };
            let (sender, receiver) = mpsc::channel();
            sender
                .send(DrainMessage::CancellationRequested)
                .expect("the cancellation notice must remain connected");
            sender
                .send(DrainMessage::Completed(DrainStream::Stdout))
                .expect("the stdout notice must remain connected");
            sender
                .send(DrainMessage::Completed(DrainStream::Stderr))
                .expect("the stderr notice must remain connected");
            let mut stop = StopOnce::Available;

            let terminal = receive_owned_child(&mut child, &receiver, &mut stop);

            assert_eq!(terminal.resolution, ChildResolution::Completed);
            assert_eq!(terminal.reaped.status, status);
            assert!(terminal.lifecycle.is_none());
            assert_eq!(child.try_wait_calls, 1);
            assert_eq!(child.kill_calls, 0);
        }

        #[test]
        fn interrupted_cancellation_observation_preserves_later_natural_completion() {
            let status = success_status();
            let mut child = ObservedWitness {
                observations: VecDeque::from([
                    ObservationStep::Running,
                    ObservationStep::Interrupted,
                    ObservationStep::Reaped(status),
                ]),
                kill_result: None,
                try_wait_calls: 0,
                kill_calls: 0,
            };
            let (sender, receiver) = mpsc::channel();
            sender
                .send(DrainMessage::CancellationRequested)
                .expect("the cancellation notice must remain connected");
            sender
                .send(DrainMessage::Completed(DrainStream::Stdout))
                .expect("the stdout notice must remain connected");
            sender
                .send(DrainMessage::Completed(DrainStream::Stderr))
                .expect("the stderr notice must remain connected");
            let mut stop = StopOnce::Available;

            let terminal = receive_owned_child(&mut child, &receiver, &mut stop);

            assert_eq!(terminal.resolution, ChildResolution::Completed);
            assert_eq!(terminal.reaped.status, status);
            assert!(terminal.lifecycle.is_none());
            assert_eq!(child.try_wait_calls, 3);
            assert_eq!(child.kill_calls, 0);
        }

        #[test]
        fn interrupted_cancellation_observation_accepts_only_later_running_child() {
            let status = success_status();
            let mut child = ObservedWitness {
                observations: VecDeque::from([
                    ObservationStep::Running,
                    ObservationStep::Interrupted,
                    ObservationStep::Running,
                    ObservationStep::Reaped(status),
                ]),
                kill_result: Some(Ok(())),
                try_wait_calls: 0,
                kill_calls: 0,
            };
            let (sender, receiver) = mpsc::channel();
            sender
                .send(DrainMessage::CancellationRequested)
                .expect("the cancellation notice must remain connected");
            sender
                .send(DrainMessage::Completed(DrainStream::Stdout))
                .expect("the stdout notice must remain connected");
            sender
                .send(DrainMessage::Completed(DrainStream::Stderr))
                .expect("the stderr notice must remain connected");
            let mut stop = StopOnce::Available;

            let terminal = receive_owned_child(&mut child, &receiver, &mut stop);

            assert_eq!(terminal.resolution, ChildResolution::Cancelled);
            assert_eq!(terminal.reaped.status, status);
            assert!(terminal.lifecycle.is_none());
            assert_eq!(child.try_wait_calls, 4);
            assert_eq!(child.kill_calls, 1);
        }

        #[test]
        fn initial_interrupted_observation_retries_without_stopping_the_child() {
            let status = success_status();
            let mut child = ObservedWitness {
                observations: VecDeque::from([
                    ObservationStep::Interrupted,
                    ObservationStep::Reaped(status),
                ]),
                kill_result: None,
                try_wait_calls: 0,
                kill_calls: 0,
            };
            let (sender, receiver) = mpsc::channel();
            sender
                .send(DrainMessage::Completed(DrainStream::Stdout))
                .expect("the stdout notice must remain connected");
            sender
                .send(DrainMessage::Completed(DrainStream::Stderr))
                .expect("the stderr notice must remain connected");
            let mut stop = StopOnce::Available;

            let terminal = receive_owned_child(&mut child, &receiver, &mut stop);

            assert_eq!(terminal.resolution, ChildResolution::Completed);
            assert_eq!(terminal.reaped.status, status);
            assert!(terminal.lifecycle.is_none());
            assert_eq!(child.try_wait_calls, 2);
            assert_eq!(child.kill_calls, 0);
        }

        #[test]
        fn exit_between_observation_and_stop_remains_cancelled() {
            let status = success_status();
            let mut child = ObservedWitness {
                observations: VecDeque::from([
                    ObservationStep::Running,
                    ObservationStep::Running,
                    ObservationStep::Reaped(status),
                ]),
                kill_result: Some(Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the child exited before the stop",
                ))),
                try_wait_calls: 0,
                kill_calls: 0,
            };
            let (sender, receiver) = mpsc::channel();
            sender
                .send(DrainMessage::CancellationRequested)
                .expect("the cancellation notice must remain connected");
            sender
                .send(DrainMessage::StopRequested(DrainStream::Stdout))
                .expect("the stdout notice must remain connected");
            sender
                .send(DrainMessage::Completed(DrainStream::Stderr))
                .expect("the stderr notice must remain connected");
            let mut stop = StopOnce::Available;

            let terminal = receive_owned_child(&mut child, &receiver, &mut stop);

            assert_eq!(terminal.resolution, ChildResolution::Cancelled);
            assert_eq!(terminal.reaped.status, status);
            assert!(terminal.lifecycle.is_none());
            assert_eq!(child.try_wait_calls, 3);
            assert_eq!(child.kill_calls, 1);
        }

        #[test]
        fn admits_private_reaped_child_transition_only_after_cancellation() {
            let request = request("echo", &["admitted"]);
            let cancellation = Cancellation::new();
            let child = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            };

            assert!(
                CancelledChild::started_and_reaped(request.clone(), child.clone(), &cancellation,)
                    .is_none()
            );

            let outcome: ChildExecution<ChildResult, CancelledChild> = {
                cancellation.request();
                ChildExecution::Cancelled(
                    CancelledChild::started_and_reaped(
                        request.clone(),
                        child.clone(),
                        &cancellation,
                    )
                    .expect("the injected cancellation must be requested"),
                )
            };

            assert!(matches!(&outcome, ChildExecution::Cancelled(_)));
            let ChildExecution::Cancelled(cancelled) = outcome else {
                return;
            };
            assert_eq!(cancelled.request(), &request);
            assert_eq!(cancelled.child(), Some(&child));
            assert!(cancellation.requested());
        }

        #[test]
        fn refuses_a_started_child_missing_its_stdout_pipe() {
            let probe = request("true", &[]);
            let mut child = Command::new("true")
                .spawn()
                .expect("the child witness must start");

            let error = drain_started_owned_child(
                &mut child,
                &probe,
                Box::new(move |stdout, _notifier| {
                    drain_capture_with_limit(stdout, MAX_CAPTURE_BYTES)
                }),
                Box::new(|stderr, _notifier| drain_capture(stderr)),
                Box::new(finish_child),
            )
            .expect_err("a missing stdout pipe must refuse");

            let Error::Lifecycle {
                operation, detail, ..
            } = error
            else {
                panic!("unexpected missing-pipe refusal: {error}");
            };
            assert_eq!(operation, "open stdout pipe");
            assert_eq!(detail, "the piped child returned no standard output handle");
        }

        #[test]
        fn retains_a_missing_pipe_in_the_generated_child_state() {
            let probe = request("true", &[]);
            let mut child = Command::new("true")
                .spawn()
                .expect("the child witness must start");

            let state = execute_started_captured_child(&mut child, &probe, MAX_CAPTURE_BYTES);

            let GeneratedChildState::StartedAndQuiescent(Err(OrdinaryChildFailure::Lifecycle {
                operation,
                detail,
                ..
            })) = state
            else {
                panic!("the missing pipe must remain a post-start lifecycle refusal");
            };
            assert_eq!(operation, "open stdout pipe");
            assert_eq!(detail, "the piped child returned no standard output handle");
        }

        #[test]
        fn refuses_a_started_child_missing_its_stderr_pipe() {
            let probe = request("true", &[]);
            let mut child = Command::new("true")
                .stdout(Stdio::piped())
                .spawn()
                .expect("the child witness must start");

            let error = drain_started_owned_child(
                &mut child,
                &probe,
                Box::new(move |stdout, _notifier| {
                    drain_capture_with_limit(stdout, MAX_CAPTURE_BYTES)
                }),
                Box::new(|stderr, _notifier| drain_capture(stderr)),
                Box::new(finish_child),
            )
            .expect_err("a missing stderr pipe must refuse");

            let Error::Lifecycle {
                operation, detail, ..
            } = error
            else {
                panic!("unexpected missing-pipe refusal: {error}");
            };
            assert_eq!(operation, "open stderr pipe");
            assert_eq!(detail, "the piped child returned no standard error handle");
        }

        #[test]
        fn stops_and_reaps_after_a_stream_read_refusal() {
            let probe = request("sleep", &["5"]);
            let mut child = Command::new("sleep")
                .arg("5")
                .spawn()
                .expect("the child witness must start");

            let drained = drain_child(
                &mut child,
                RefusingReader,
                io::Cursor::new(Vec::new()),
                MAX_CAPTURE_BYTES,
            );
            let error = finish_child(&probe, drained).expect_err("the read refusal must propagate");

            assert!(
                matches!(error, Error::ReadStdout { .. }),
                "unexpected refusal: {error}"
            );
        }

        #[test]
        fn stops_reaps_and_joins_after_a_drain_panic() {
            let probe = request("sleep", &["5"]);
            let mut child = Command::new("sleep")
                .arg("5")
                .spawn()
                .expect("the child witness must start");

            let drained = drain_child(
                &mut child,
                PanickingReader,
                io::Cursor::new(Vec::new()),
                MAX_CAPTURE_BYTES,
            );
            let error = finish_child(&probe, drained).expect_err("the join refusal must propagate");

            assert!(
                matches!(
                    error,
                    Error::Lifecycle {
                        operation: "join stdout drain",
                        ..
                    }
                ),
                "unexpected refusal: {error}"
            );
        }

        #[test]
        fn recovers_one_wait_refusal_with_one_stop_and_a_real_reap() {
            let errors = VecDeque::from([io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the first wait refused",
            )]);
            let mut child = InjectedWaitChild::sleeping(errors);
            let mut stop = StopOnce::Available;

            let reaped = reap_child(&mut child, &mut stop);

            assert!(!reaped.status.success());
            let failure = reaped
                .recovery_failure
                .expect("the recovered first wait refusal must remain");
            assert_eq!(failure.operation, "reap child");
            assert_eq!(failure.detail, "the first wait refused");
            assert_eq!(child.wait_calls, 2);
            assert_eq!(child.kill_calls, 1);
            assert_eq!(
                child
                    .child
                    .try_wait()
                    .expect("the reaped child state must remain readable"),
                Some(reaped.status)
            );
        }

        #[test]
        fn retries_persistent_wait_refusals_with_one_stop_and_backoff() {
            let errors = VecDeque::from([
                io::Error::new(io::ErrorKind::PermissionDenied, "the first wait refused"),
                io::Error::other("the second wait refused"),
            ]);
            let mut child = InjectedWaitChild::sleeping(errors);
            let mut stop = StopOnce::Available;
            let started = Instant::now();

            let reaped = reap_child(&mut child, &mut stop);

            assert!(!reaped.status.success());
            assert_eq!(child.wait_calls, 3);
            assert_eq!(child.kill_calls, 1);
            assert!(started.elapsed() >= WAIT_RETRY_BACKOFF.saturating_mul(2));
            let failure = reaped
                .recovery_failure
                .expect("the first persistent wait refusal must remain");
            assert_eq!(failure.detail, "the first wait refused");
        }

        #[test]
        fn retries_an_interrupted_wait_without_stopping_the_child() {
            let errors = VecDeque::from([io::Error::new(
                io::ErrorKind::Interrupted,
                "the wait was interrupted",
            )]);
            let mut child = InjectedWaitChild {
                child: Command::new("true")
                    .spawn()
                    .expect("the interrupted wait witness must start"),
                wait_errors: errors,
                wait_calls: 0,
                kill_calls: 0,
            };
            let mut stop = StopOnce::Available;

            let reaped = reap_child(&mut child, &mut stop);

            assert!(reaped.status.success());
            assert!(reaped.recovery_failure.is_none());
            assert_eq!(child.wait_calls, 2);
            assert_eq!(child.kill_calls, 0);
        }

        #[cfg(unix)]
        #[test]
        fn classifies_echild_as_fail_stop_before_any_signal() {
            let error = io::Error::from_raw_os_error(Errno::CHILD.raw_os_error());

            let refusal = classify_wait_refusal(&error);

            assert_eq!(refusal, WaitRefusal::FailStop);
        }

        #[cfg(unix)]
        #[test]
        fn fail_stops_a_child_with_irretrievable_status() {
            CHILD_FAIL_STOP_ENTERED.store(false, Ordering::Release);
            drop(thread::spawn(|| {
                let errors =
                    VecDeque::from([io::Error::from_raw_os_error(Errno::CHILD.raw_os_error())]);
                let mut child = InjectedWaitChild::sleeping(errors);
                let mut stop = StopOnce::Available;
                drop(reap_child(&mut child, &mut stop));
            }));

            while !CHILD_FAIL_STOP_ENTERED.load(Ordering::Acquire) {
                thread::yield_now();
            }
        }

        #[test]
        fn retains_worker_panics_and_receiver_disconnects() {
            let panic: thread::Result<thread::Result<Result<(), ()>>> = Err(Box::new("panic"));
            let flattened = flatten_drain_join(panic);

            let mut child = Command::new("sleep")
                .arg("5")
                .spawn()
                .expect("the disconnect child must start");
            let (sender, receiver) = mpsc::channel();
            drop(sender);
            let mut stop = StopOnce::Available;
            let terminal = receive_owned_child(&mut child, &receiver, &mut stop);

            drop(flattened.expect_err("the worker panic payload must remain"));
            assert_eq!(
                terminal
                    .lifecycle
                    .expect("a disconnected drain channel must refuse")
                    .operation,
                "receive output drain"
            );
        }

        #[test]
        fn ignores_an_already_dead_child_stop_result() {
            let mut child = StopWitness {
                failure: Some(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the child already exited",
                )),
                kill_calls: 0,
            };
            let mut stop = StopOnce::Available;
            let mut lifecycle = None;

            stop.request(&mut child, &mut lifecycle, "kill child");
            stop.request(&mut child, &mut lifecycle, "kill child");

            assert!(lifecycle.is_none());
            assert_eq!(child.kill_calls, 1);
        }

        #[test]
        fn records_one_non_terminal_child_stop_refusal() {
            let mut child = StopWitness {
                failure: Some(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the stop witness refused",
                )),
                kill_calls: 0,
            };
            let mut stop = StopOnce::Available;
            let mut lifecycle = None;

            stop.request(&mut child, &mut lifecycle, "kill child");
            stop.request(&mut child, &mut lifecycle, "kill child");

            let failure = lifecycle.expect("a non-terminal stop refusal must remain");
            assert_eq!(failure.operation, "kill child");
            assert_eq!(failure.detail, "the stop witness refused");
            assert_eq!(child.kill_calls, 1);
        }

        #[test]
        fn retains_the_first_lifecycle_refusal() {
            let mut slot = Some(LifecycleFailure {
                operation: "first",
                detail: "first refusal".to_owned(),
            });

            record_lifecycle(
                &mut slot,
                LifecycleFailure {
                    operation: "second",
                    detail: "second refusal".to_owned(),
                },
            );

            let retained = slot.expect("the first refusal must remain");
            assert_eq!(retained.operation, "first");
            assert_eq!(retained.detail, "first refusal");
        }

        #[test]
        fn reports_a_stdout_join_refusal() {
            let mut drained = successful_drained_child();
            drained.stdout = Err(Box::new("the stdout witness refused"));

            let error = finish_child(&request("probe", &[]), drained)
                .expect_err("the stdout join refusal must propagate");

            assert!(
                matches!(
                    error,
                    Error::Lifecycle {
                        operation: "join stdout drain",
                        ..
                    }
                ),
                "unexpected refusal: {error}"
            );
        }

        #[test]
        fn reports_a_stderr_join_refusal() {
            let mut drained = successful_drained_child();
            drained.stderr = Err(Box::new("the stderr witness refused"));

            let error = finish_child(&request("probe", &[]), drained)
                .expect_err("the stderr join refusal must propagate");

            assert!(
                matches!(
                    error,
                    Error::Lifecycle {
                        operation: "join stderr drain",
                        ..
                    }
                ),
                "unexpected refusal: {error}"
            );
        }

        #[test]
        fn reports_a_stdout_read_refusal() {
            let mut drained = successful_drained_child();
            drained.stdout = Ok(Err(DrainFailure {
                detail: "stdout refused".to_owned(),
                partial: Capture::empty(),
            }));

            let error = finish_child(&request("probe", &[]), drained)
                .expect_err("the stdout read refusal must propagate");

            assert!(
                matches!(error, Error::ReadStdout { .. }),
                "unexpected refusal: {error}"
            );
        }

        #[test]
        fn reports_a_stderr_read_refusal() {
            let mut drained = successful_drained_child();
            drained.stderr = Ok(Err(DrainFailure {
                detail: "stderr refused".to_owned(),
                partial: Capture::empty(),
            }));

            let error = finish_child(&request("probe", &[]), drained)
                .expect_err("the stderr read refusal must propagate");

            assert!(
                matches!(error, Error::ReadStderr { .. }),
                "unexpected refusal: {error}"
            );
        }

        #[test]
        fn reports_a_recorded_lifecycle_refusal() {
            let mut drained = successful_drained_child();
            drained.lifecycle = Some(LifecycleFailure {
                operation: "receive output drain",
                detail: "the receive witness refused".to_owned(),
            });

            let error = finish_child(&request("probe", &[]), drained)
                .expect_err("the lifecycle refusal must propagate");

            assert!(
                matches!(
                    error,
                    Error::Lifecycle {
                        operation: "receive output drain",
                        ..
                    }
                ),
                "unexpected refusal: {error}"
            );
        }

        #[test]
        fn reports_a_recovered_reap_refusal() {
            let mut drained = successful_drained_child();
            drained.reaped.recovery_failure = Some(LifecycleFailure {
                operation: "reap child",
                detail: "the reap witness refused".to_owned(),
            });

            let error = finish_child(&request("probe", &[]), drained)
                .expect_err("the reap refusal must propagate");

            assert!(
                matches!(
                    error,
                    Error::Lifecycle {
                        operation: "reap child",
                        ..
                    }
                ),
                "unexpected refusal: {error}"
            );
        }

        #[test]
        fn records_a_stream_read_refusal() {
            let error = drain_capture(&mut RefusingReader)
                .expect_err("the read refusal must stop the drain");

            assert_eq!(error.detail, "the read witness refused");
            assert_eq!(error.partial, Capture::empty());
        }

        #[test]
        fn refuses_a_stream_total_above_u64() {
            let error = drain_capture_from(&mut io::Cursor::new(b"x"), Vec::new(), u64::MAX)
                .expect_err("an overflowing total must refuse");

            assert_eq!(error.partial.total_bytes(), u64::MAX);
        }

        #[test]
        fn refuses_a_retained_prefix_above_its_bound() {
            let retained = vec![b'x'; MAX_CAPTURE_BYTES.wrapping_add(1)];
            let total = u64::try_from(retained.len()).expect("the retained size must fit u64");

            let error = drain_capture_from(&mut io::Cursor::new(b"x"), retained, total)
                .expect_err("an oversized retained prefix must refuse");

            assert_eq!(error.partial.total_bytes(), total.wrapping_add(1));
        }

        #[test]
        fn refuses_a_reader_length_above_its_buffer() {
            let error = drain_capture(&mut OversizedReader)
                .expect_err("a contract-breaking reader must refuse");

            assert_eq!(
                error.partial,
                Capture::new("", 16 * 1024 + 1)
                    .expect("the claimed reader length must remain observable")
            );
        }

        #[test]
        fn keeps_capture_evidence_invariant_across_read_chunking() {
            let payload = vec![b'x'; MAX_CAPTURE_BYTES.wrapping_add(8192)];
            let mut contiguous = io::Cursor::new(payload.clone());
            let mut chunked = ChunkedReader {
                inner: io::Cursor::new(payload),
                limit: 1039,
            };

            let contiguous_capture =
                drain_capture(&mut contiguous).expect("the contiguous capture must build");
            let chunked_capture =
                drain_capture(&mut chunked).expect("the chunked capture must build");

            assert_eq!(contiguous_capture, chunked_capture);
        }

        #[test]
        fn bounds_both_streams_while_recording_exact_totals() {
            let total_bytes = MAX_CAPTURE_BYTES.wrapping_add(8192);
            let total_argument = total_bytes.to_string();
            let script = "import os,sys;size=int(sys.argv[1]);chunk=8192;\
                      [(os.write(1,b'o'*chunk),os.write(2,b'e'*chunk)) \
                       for _ in range(size//chunk)]";
            let executor = ProcessExecutor;
            let request = request("python3", &["-c", script, &total_argument]);

            let result = executor.execute(&request).expect("the child must run");
            let exact_total = u64::try_from(total_bytes).expect("the capture size must fit u64");
            let expected = ChildResult {
                completion: Completion::Succeeded,
                observation: super::super::captured_observation(
                    &request,
                    Capture::new(&"o".repeat(MAX_CAPTURE_BYTES), exact_total)
                        .expect("the stdout capture must build"),
                    Capture::new(&"e".repeat(MAX_CAPTURE_BYTES), exact_total)
                        .expect("the stderr capture must build"),
                ),
            };

            assert_eq!(result, expected);
        }

        #[test]
        fn retains_structured_stdout_beyond_the_diagnostic_bound() {
            let total_bytes = MAX_CAPTURE_BYTES.wrapping_add(8192);
            let total_argument = total_bytes.to_string();
            let script = "import os,sys;os.write(1,b'x'*int(sys.argv[1]))";
            let executor = ProcessExecutor;
            let diagnostic = request("python3", &["-c", script, &total_argument]);

            let structured = ChildRequest {
                stdout_capture: StdoutCapture::Structured,
                ..diagnostic
            };

            let result = executor
                .execute(&structured)
                .expect("the structured child must run");

            assert_eq!(result.observation.stdout().retained().len(), total_bytes);
            assert!(!result.observation.stdout().is_truncated());
            assert_eq!(result.observation.stderr(), &Capture::empty());
        }

        #[test]
        fn records_an_unsuccessful_exit_code() {
            let executor = ProcessExecutor;

            let result = executor
                .execute(&request("false", &[]))
                .expect("the child must run");

            let Completion::Failed { exit } = result.completion else {
                panic!("a false exit must fail: {result:?}");
            };
            assert!(
                matches!(exit, FailedExit::Code { .. }),
                "unexpected exit: {exit:?}"
            );
        }

        #[cfg(unix)]
        #[test]
        fn records_a_signal_terminated_child() {
            let executor = ProcessExecutor;

            let result = executor
                .execute(&request("sh", &["-c", "kill -KILL $$"]))
                .expect("the child must run");

            assert_eq!(
                result.completion,
                Completion::Failed {
                    exit: FailedExit::Signal {
                        signal: NonZeroU8::new(9).expect("SIGKILL must be non-zero"),
                    },
                }
            );
        }

        #[test]
        fn drops_an_incomplete_multibyte_character_at_the_capture_bound() {
            let prefix_bytes = MAX_CAPTURE_BYTES.wrapping_sub(1);
            let prefix_argument = prefix_bytes.to_string();
            let script = "import os,sys;size=int(sys.argv[1]);\
                          os.write(1,b'a'*size+b'\\xc3\\xa9')";
            let executor = ProcessExecutor;
            let request = request("python3", &["-c", script, &prefix_argument]);

            let result = executor.execute(&request).expect("the child must run");

            assert_eq!(
                result.observation.stdout().retained(),
                "a".repeat(prefix_bytes)
            );
            assert_eq!(
                result.observation.stdout().total_bytes(),
                u64::try_from(prefix_bytes.wrapping_add(2)).expect("the capture size must fit u64")
            );
        }

        #[test]
        fn refuses_a_program_that_cannot_start() {
            let executor = ProcessExecutor;

            let error = executor
                .execute(&request("rust-test-isolator-absent-program", &[]))
                .expect_err("a missing program must refuse");

            assert!(
                error.to_string().contains("could not run"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn passes_only_the_requested_environment() {
            let executor = ProcessExecutor;
            let mut probe = request("env", &[]);
            probe
                .environment
                .push(("RUST_TEST_ISOLATOR_PROBE".to_owned(), "present".to_owned()));

            let result = executor.execute(&probe).expect("the child must run");

            assert!(
                result
                    .observation
                    .stdout()
                    .retained()
                    .contains("RUST_TEST_ISOLATOR_PROBE=present"),
                "the requested variable must reach the child"
            );
        }

        #[test]
        fn runs_the_child_in_the_requested_directory() {
            let executor = ProcessExecutor;
            let mut probe = request("pwd", &[]);
            probe.directory = env::temp_dir();

            let result = executor.execute(&probe).expect("the child must run");

            assert!(
                !result.observation.stdout().retained().is_empty(),
                "the child must report a directory"
            );
        }
    }

    mod bounded {
        use super::request;
        use crate::model::task::MAX_CAPTURE_BYTES;
        use crate::process::{Executor as _, ProcessExecutor};

        #[test]
        fn keeps_a_small_capture_complete() {
            let executor = ProcessExecutor;

            let result = executor
                .execute(&request("echo", &["small"]))
                .expect("the child must run");

            assert!(
                !result.observation.stdout().is_truncated(),
                "a small capture is complete"
            );
            assert!(
                result.observation.stdout().retained().len() <= MAX_CAPTURE_BYTES,
                "the bound always holds"
            );
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::inline_modules,
    reason = "property contracts stay inline with the production function they verify"
)]
mod proptests {
    mod cargo_environment {
        use crate::process::cargo_environment;
        use proptest::prelude::*;
        use std::path::Path;

        proptest! {
            #[test]
            fn binds_every_generated_worker_to_private_builds_and_shared_resolution(
                worker in "[a-z]{1,12}",
                resolution in "[a-z]{1,12}",
            ) {
                let target = format!("/owned/{worker}/target");
                let lockfile = format!("/owned/{resolution}/Cargo.lock");
                let environment = cargo_environment(Path::new(&target), Path::new(&lockfile));
                prop_assert_eq!(environment, vec![
                    ("CARGO_TARGET_DIR".to_owned(), target.clone()),
                    ("CARGO_BUILD_BUILD_DIR".to_owned(), target),
                    ("CARGO_RESOLVER_LOCKFILE_PATH".to_owned(), lockfile),
                ]);
            }
        }
    }

    /// The `ArtifactCause` contracts.
    mod artifact_cause {
        /// The `fmt` trait contracts.
        mod fmt {
            /// The `Display` contracts.
            mod display {
                /// The `Display::fmt` contract.
                mod fmt {
                    #![expect(
                        clippy::expect_used,
                        reason = "the bounded generated refusal count cannot overflow"
                    )]

                    use crate::process::tests::artifact_cause::fmt::display::fmt::assert_every_typed_artifact_cause;
                    use crate::process::{ArtifactCause, ArtifactRollbackRefusal};
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn reports_every_bounded_rollback_refusal_count(
                            additional_count in usize::MIN..64,
                        ) {
                            assert_every_typed_artifact_cause();
                            let refusal = ArtifactRollbackRefusal {
                                operation: "remove created artifact leaf",
                                path: "/owned/list.json".into(),
                                detail: "permission denied".to_owned(),
                            };
                            let cause = ArtifactCause::Rollback {
                                primary: Box::new(ArtifactCause::Io {
                                    operation: "setup",
                                    detail: "refused".to_owned(),
                                }),
                                first_refusal: refusal.clone(),
                                additional_refusals: vec![refusal; additional_count],
                            };
                            let expected_count = additional_count
                                .checked_add(1)
                                .expect("the bounded refusal count cannot overflow");

                            prop_assert_eq!(
                                cause.to_string(),
                                format!(
                                    "setup failed: refused; {} descriptor-relative rollback operation(s) refused",
                                    expected_count,
                                )
                            );
                        }
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    mod artifact_mode_value {
        use crate::process::artifact_mode_value;
        use proptest::prelude::*;
        use rustix::fs::RawMode;

        proptest! {
            #[test]
            fn preserves_every_artifact_permission(
                case in prop_oneof![
                    Just::<(RawMode, u32)>((0o600, 0o600)),
                    Just::<(RawMode, u32)>((0o700, 0o700)),
                ],
            ) {
                let (mode, expected) = case;

                let stable = artifact_mode_value(mode);

                prop_assert_eq!(stable, expected);
            }
        }
    }

    #[cfg(unix)]
    mod owned_root_identity {
        #[expect(
            clippy::expect_used,
            reason = "property setup must panic rather than discard an invalid filesystem fixture"
        )]
        mod capture {
            use crate::model::repository::AbsolutePath;
            use crate::process::{ArtifactCause, OwnedRootIdentity};
            use proptest::prelude::*;
            use std::fs;
            use std::os::unix::fs::{PermissionsExt as _, symlink};

            #[derive(Clone, Copy)]
            enum RootShape {
                Missing,
                NotDirectory,
                WrongMode,
                OwnerOnlyDirectory,
                Symlink,
            }

            impl RootShape {
                const ALL: [Self; 5] = [
                    Self::Missing,
                    Self::NotDirectory,
                    Self::WrongMode,
                    Self::OwnerOnlyDirectory,
                    Self::Symlink,
                ];
            }

            #[derive(Debug, PartialEq, Eq)]
            enum CaptureOutcome {
                Io,
                NotDirectory,
                WrongMode,
                Captured(AbsolutePath),
                Symlink,
                Unexpected(ArtifactCause),
            }

            fn capture_outcome(
                captured: Result<OwnedRootIdentity, ArtifactCause>,
            ) -> CaptureOutcome {
                match captured {
                    Err(ArtifactCause::Io { .. }) => CaptureOutcome::Io,
                    Err(ArtifactCause::NotDirectory { .. }) => CaptureOutcome::NotDirectory,
                    Err(ArtifactCause::WrongMode { .. }) => CaptureOutcome::WrongMode,
                    Ok(identity) => CaptureOutcome::Captured(identity.path().clone()),
                    Err(ArtifactCause::Symlink { .. }) => CaptureOutcome::Symlink,
                    Err(error) => CaptureOutcome::Unexpected(error),
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn classifies_every_generated_root_shape(name in "[a-z][a-z0-9]{0,15}") {
                    let parent = tempfile::tempdir().expect("the fixture parent must exist");
                    for (index, shape) in RootShape::ALL.into_iter().enumerate() {
                        let path = parent.path().join(format!("{name}-{index}"));
                        match shape {
                            RootShape::NotDirectory => {
                                fs::File::create(&path)
                                    .expect("the generated file root must exist");
                            }
                            RootShape::WrongMode => {
                                fs::create_dir_all(&path).expect("the generated root must exist");
                                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                                    .expect("the generated root mode must be set");
                            }
                            RootShape::OwnerOnlyDirectory => {
                                fs::create_dir_all(&path).expect("the generated root must exist");
                                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                                    .expect("the generated root mode must be set");
                            }
                            RootShape::Symlink => {
                                symlink(parent.path(), &path)
                                    .expect("the generated symbolic-link root must exist");
                            }
                            RootShape::Missing => {}
                        }
                        let absolute = AbsolutePath::parse(
                            path.to_str().expect("the generated root path must be UTF-8"),
                        )
                        .expect("the generated root must be absolute");

                        let captured = OwnedRootIdentity::capture(absolute.clone());

                        let expected = match shape {
                            RootShape::Missing => CaptureOutcome::Io,
                            RootShape::NotDirectory => CaptureOutcome::NotDirectory,
                            RootShape::WrongMode => CaptureOutcome::WrongMode,
                            RootShape::OwnerOnlyDirectory => {
                                CaptureOutcome::Captured(absolute)
                            }
                            RootShape::Symlink => CaptureOutcome::Symlink,
                        };
                        prop_assert_eq!(capture_outcome(captured), expected);
                    }
                }
            }
        }

        #[expect(
            clippy::expect_used,
            reason = "property setup must panic rather than discard an invalid filesystem fixture"
        )]
        mod create_artifact_executor {
            use crate::model::repository::AbsolutePath;
            use crate::process::{OwnedRootIdentity, tests::artifact_creation};
            use alloc::collections::BTreeSet;
            use core::iter::repeat_with;
            use core::ops::Range;
            use proptest::prelude::*;
            use std::fs;
            use std::os::unix::fs::PermissionsExt as _;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn allocates_every_generated_child_sequence(
                    name in "[a-z][a-z0-9]{0,15}",
                    count in Range::<u8> { start: 1, end: 9 },
                ) {
                    let parent = tempfile::tempdir().expect("the fixture parent must exist");
                    let path = parent.path().join(name);
                    fs::create_dir_all(&path).expect("the generated root must exist");
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                        .expect("the generated root must be owner-only");
                    let absolute = AbsolutePath::parse(
                        path.to_str().expect("the generated root path must be UTF-8"),
                    )
                    .expect("the generated root must be absolute");
                    let capability = OwnedRootIdentity::capture(absolute)
                        .expect("the generated root capability must open");

                    let roots = repeat_with(|| {
                            capability
                                .create_artifact_executor()
                                .map(|executor| executor.root.path.to_string())
                        })
                        .take(usize::from(count))
                        .collect::<Result<Vec<_>, _>>()
                        .expect("the bounded child sequence must allocate");

                    prop_assert_eq!(roots.len(), usize::from(count));
                    prop_assert_eq!(roots.iter().collect::<BTreeSet<_>>().len(), roots.len());
                }

                #[test]
                fn preserves_every_created_root_refusal_under_reordering(
                    rotation in Range::<usize> { start: 0, end: 8 },
                ) {
                    artifact_creation::assert_created_root_setup_refusals(rotation);
                    artifact_creation::assert_configured_child_transition_refusals();
                }
            }
        }
    }

    #[cfg(unix)]
    mod process_artifact_executor {
        #[expect(
            clippy::expect_used,
            reason = "property fixtures must fail rather than discard unexpected filesystem state"
        )]
        mod write_input {
            use crate::model::repository::{AbsolutePath, RepositoryPath};
            use crate::process::{ArtifactCause, ProcessArtifactExecutor};
            use core::num::NonZeroU64;
            use proptest::prelude::*;
            use rustix::io::Errno;
            use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
            use std::env;
            use std::fs;
            use std::io;
            use std::os::unix::fs::PermissionsExt as _;
            use std::process::Command;

            fn executor(limit: NonZeroU64) -> (tempfile::TempDir, ProcessArtifactExecutor) {
                let directory = tempfile::tempdir().expect("the owned root must exist");
                fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the owned root must be owner-only");
                let root = AbsolutePath::parse(
                    directory
                        .path()
                        .to_str()
                        .expect("the root path must be UTF-8"),
                )
                .expect("the owned root must parse");
                let executor = ProcessArtifactExecutor::new(root, limit)
                    .expect("the artifact executor must open");
                (directory, executor)
            }

            fn descriptor_prefix_length() -> impl Strategy<Value = u64> {
                prop_oneof![
                    80 => prop::sample::select(vec![0, 1, u64::from(u16::MAX)]),
                    20 => 0..=u64::from(u16::MAX),
                ]
            }

            #[test]
            fn retains_generated_descriptor_accepted_prefixes_after_write_refusal() {
                const CHILD: &str = "RTI_WRITE_INPUT_PROPERTY_FILE_LIMIT_CHILD";
                if env::var_os(CHILD).is_none() {
                    let test_name = concat!(
                        module_path!(),
                        "::retains_generated_descriptor_accepted_prefixes_after_write_refusal"
                    )
                    .strip_prefix("rust_test_isolator::")
                    .expect("the library test must carry its crate prefix");
                    let output = Command::new("sh")
                        .args(["-c", "trap '' XFSZ; exec \"$@\"", "sh"])
                        .arg(env::current_exe().expect("the test binary must resolve"))
                        .args(["--exact", test_name, "--nocapture"])
                        .env(CHILD, "1")
                        .output()
                        .expect("the file-limited property child must run");

                    let success: i32 = 0;
                    assert_eq!(output.status.code(), Some(success), "{output:?}");
                    assert_eq!(output.stderr, b"");
                    return;
                }
                proptest!(|(accepted in descriptor_prefix_length(), byte in any::<u8>())| {
                    let original = getrlimit(Resource::Fsize);
                    let total = accepted.checked_add(1).expect("the input size must fit");
                    let limit = NonZeroU64::new(total).expect("the input is not empty");
                    let (directory, executor) = executor(limit);
                    let relative = RepositoryPath::parse("projection.diff")
                        .expect("the input path must parse");
                    let input = vec![byte; usize::try_from(total).expect("the input size must fit")];
                    let expected = vec![byte; usize::try_from(accepted).expect("the prefix must fit")];
                    setrlimit(Resource::Fsize, Rlimit {
                        current: Some(accepted),
                        maximum: original.maximum,
                    }).expect("the child file-size limit must narrow");

                    let result = executor.write_input(relative, &input, limit);

                    setrlimit(Resource::Fsize, original)
                        .expect("the child file-size limit must restore");
                    prop_assert_eq!(result, Err(ArtifactCause::Io {
                        operation: "write",
                        detail: io::Error::from_raw_os_error(Errno::FBIG.raw_os_error()).to_string(),
                    }));
                    prop_assert_eq!(executor.used_bytes(), accepted);
                    prop_assert_eq!(
                        fs::read(directory.path().join("projection.diff")).expect("the partial input"),
                        expected,
                    );
                });
            }

            proptest! {
                #[test]
                fn preserves_generated_existing_inputs_without_charging_replacements(
                    leaf in "[a-z][a-z0-9]{0,15}\\.diff",
                    existing in prop::collection::vec(any::<u8>(), 0..256),
                    replacement in prop::collection::vec(any::<u8>(), 0..256),
                ) {
                    let limit = NonZeroU64::new(256).expect("the limit must exist");
                    let (directory, executor) = executor(limit);
                    let path = directory.path().join(&leaf);
                    fs::write(&path, &existing).expect("the existing input must be created");
                    let relative = RepositoryPath::parse(&leaf).expect("the input path must parse");

                    let result = executor.write_input(relative, &replacement, limit);

                    prop_assert_eq!(result, Err(ArtifactCause::Existing { path: path.clone() }));
                    prop_assert_eq!(executor.used_bytes(), 0);
                    prop_assert_eq!(fs::read(path).expect("the existing input"), existing);
                }

                #[test]
                fn writes_generated_multi_chunk_payloads_without_repeating_or_losing_bytes(
                    first in any::<u8>(),
                    tail in prop::collection::vec(any::<u8>(), 1..256),
                ) {
                    let mut input = vec![first; usize::from(u16::MAX)];
                    input.extend_from_slice(&tail);
                    let total = u64::try_from(input.len()).expect("the input size must fit");
                    let limit = NonZeroU64::new(total).expect("the input is not empty");
                    let (directory, executor) = executor(limit);
                    let relative = RepositoryPath::parse("chunks.diff").expect("the input path must parse");
                    let expected = executor.root.bind(relative.clone());

                    let result = executor.write_input(relative, &input, limit);

                    prop_assert_eq!(result, Ok(expected));
                    prop_assert_eq!(executor.used_bytes(), total);
                    prop_assert_eq!(fs::read(directory.path().join("chunks.diff")).expect("the input"), input);
                }

                #[test]
                fn preserves_every_generated_canonical_leaf_and_payload_at_its_limit(
                    leaf in "[a-z][a-z0-9]{0,15}\\.diff",
                    payload in prop::collection::vec(any::<u8>(), 0..256),
                ) {
                    let directory = tempfile::tempdir().expect("the owned root must exist");
                    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                        .expect("the owned root must be owner-only");
                    let root = AbsolutePath::parse(
                        directory
                            .path()
                            .to_str()
                            .expect("the owned root path must be UTF-8"),
                    )
                    .expect("the owned root must parse");
                    let payload_len = u64::try_from(payload.len())
                        .expect("the payload length must fit");
                    let limit = NonZeroU64::new(payload_len.max(1))
                        .expect("the input limit must be non-zero");
                    let executor = ProcessArtifactExecutor::new(root, limit)
                        .expect("the artifact executor must open");
                    let relative = RepositoryPath::parse(&leaf)
                        .expect("the generated leaf must be canonical");
                    let expected = executor.root.bind(relative.clone());

                    let path = executor.write_input(relative, &payload, limit);

                    prop_assert_eq!(path, Ok(expected));
                    let observed =
                        fs::read(directory.path().join(&leaf)).expect("the generated input must be readable");
                    prop_assert_eq!(observed.as_slice(), payload.as_slice());
                    prop_assert_eq!(executor.used_bytes(), payload_len);
                }

                #[test]
                fn refuses_every_generated_local_limit_crossing_without_charge(
                    limit in 1..u64::from(u8::MAX),
                ) {
                    let directory = tempfile::tempdir().expect("the owned root must exist");
                    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                        .expect("the owned root must be owner-only");
                    let root = AbsolutePath::parse(
                        directory
                            .path()
                            .to_str()
                            .expect("the owned root path must be UTF-8"),
                    )
                    .expect("the owned root must parse");
                    let observed = limit.checked_add(1)
                        .expect("the generated crossing must fit");
                    let aggregate = NonZeroU64::new(observed)
                        .expect("the aggregate limit must be non-zero");
                    let executor = ProcessArtifactExecutor::new(root, aggregate)
                        .expect("the artifact executor must open");
                    let relative = RepositoryPath::parse("projection.diff")
                        .expect("the generated leaf must be canonical");
                    let input = vec![
                        b'x';
                        usize::try_from(observed)
                            .expect("the generated size must fit")
                    ];

                    let refusal = executor.write_input(
                        relative,
                        &input,
                        NonZeroU64::new(limit).expect("the local limit must be non-zero"),
                    );

                    prop_assert_eq!(refusal, Err(ArtifactCause::Limit {
                        limit,
                        observed: Some(observed),
                    }));
                    prop_assert_eq!(executor.used_bytes(), 0);
                    prop_assert!(!directory.path().join("projection.diff").exists());
                }

                #[test]
                fn refuses_every_generated_aggregate_limit_crossing_without_charge(
                    limit in 1..u64::from(u8::MAX),
                ) {
                    let directory = tempfile::tempdir().expect("the owned root must exist");
                    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                        .expect("the owned root must be owner-only");
                    let root = AbsolutePath::parse(
                        directory
                            .path()
                            .to_str()
                            .expect("the owned root path must be UTF-8"),
                    )
                    .expect("the owned root must parse");
                    let executor = ProcessArtifactExecutor::new(
                        root,
                        NonZeroU64::new(limit).expect("the aggregate limit must be non-zero"),
                    )
                    .expect("the artifact executor must open");
                    let relative = RepositoryPath::parse("projection.diff")
                        .expect("the generated leaf must be canonical");
                    let observed = limit.checked_add(1)
                        .expect("the generated crossing must fit");
                    let input = vec![
                        b'x';
                        usize::try_from(observed)
                            .expect("the generated size must fit")
                    ];

                    let refusal = executor.write_input(
                        relative,
                        &input,
                        NonZeroU64::new(observed)
                            .expect("the local limit must be non-zero"),
                    );

                    prop_assert_eq!(refusal, Err(ArtifactCause::AggregateLimit {
                        limit,
                        observed: Some(observed),
                    }));
                    prop_assert_eq!(executor.used_bytes(), 0);
                    prop_assert!(!directory.path().join("projection.diff").exists());
                }
            }
        }

        #[expect(
            clippy::expect_used,
            reason = "property setup must panic rather than discard an invalid filesystem fixture"
        )]
        mod child_parent_generated_request {
            use crate::model::repository::{AbsolutePath, RepositoryPath};
            use crate::process::{ChildRequest, ProcessArtifactExecutor, StdoutCapture};
            use core::cell::RefCell;
            use core::num::NonZeroU64;
            use proptest::prelude::*;
            use std::fs;
            use std::os::unix::fs::PermissionsExt as _;
            use std::path::PathBuf;

            proptest! {
                #[test]
                fn binds_every_generated_canonical_child_output(
                    parent in "[a-z][a-z0-9]{0,7}",
                    leaf in "[a-z][a-z0-9]{0,7}\\.json",
                    limit in 1..=u64::from(u16::MAX),
                ) {
                    let directory = tempfile::tempdir().expect("the owned root must exist");
                    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                        .expect("the owned root must be owner-only");
                    let root = AbsolutePath::parse(
                        directory
                            .path()
                            .to_str()
                            .expect("the owned root path must be UTF-8"),
                    )
                    .expect("the owned root must parse");
                    let executor = ProcessArtifactExecutor::new(
                        root,
                        NonZeroU64::new(limit).expect("the aggregate limit must be non-zero"),
                    )
                    .expect("the artifact executor must open");
                    let relative = RepositoryPath::parse(&format!("{parent}/{leaf}"))
                        .expect("the generated path must be canonical");
                    let observed = RefCell::new(None);

                    let generated = executor.child_parent_generated_request(
                        relative.clone(),
                        NonZeroU64::new(limit).expect("the local limit must be non-zero"),
                        |output| {
                            observed.replace(Some(output.clone()));
                            ChildRequest {
                                program: leaf.clone(),
                                arguments: Vec::new(),
                                directory: PathBuf::from("/workspace"),
                                environment: Vec::new(),
                                stdout_capture: StdoutCapture::Diagnostic,
                            }
                        },
                    );

                    let observed_output = observed.into_inner();
                    prop_assert_eq!(observed_output.as_ref(), Some(generated.output()));
                    prop_assert_eq!(generated.output().relative(), &relative);
                    prop_assert_eq!(generated.limit().get(), limit);
                    prop_assert_eq!(generated.child().program.as_str(), leaf.as_str());
                }
            }
        }

        #[expect(
            clippy::expect_used,
            reason = "property setup must panic rather than discard an invalid filesystem fixture"
        )]
        mod new {
            use crate::model::repository::AbsolutePath;
            use crate::process::{ArtifactCause, Errno, ProcessArtifactExecutor};
            use core::num::NonZeroU64;
            use proptest::prelude::*;
            use std::fs;
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            use std::path::Path;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn classifies_every_generated_root_shape(name in "[a-z][a-z0-9]{0,15}") {
                    let parent = tempfile::tempdir().expect("the fixture parent must exist");
                    let target = parent.path().join("target");
                    fs::create_dir_all(&target).expect("the symlink target must exist");
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o700))
                        .expect("the symlink target must be owner-only");
                    let missing = parent.path().join(format!("{name}-missing"));
                    let file = parent.path().join(format!("{name}-file"));
                    fs::File::create(&file).expect("the generated file root must exist");
                    let wide = parent.path().join(format!("{name}-wide"));
                    fs::create_dir_all(&wide).expect("the generated wide root must exist");
                    fs::set_permissions(&wide, fs::Permissions::from_mode(0o755))
                        .expect("the generated wide root mode must be set");
                    let linked = parent.path().join(format!("{name}-linked"));
                    symlink(&target, &linked).expect("the generated symlink root must exist");
                    let owned = parent.path().join(format!("{name}-owned"));
                    fs::create_dir_all(&owned).expect("the generated owned root must exist");
                    fs::set_permissions(&owned, fs::Permissions::from_mode(0o700))
                        .expect("the generated owned root mode must be set");
                    let limit = NonZeroU64::new(64).expect("the limit must be non-zero");
                    let absolute = |path: &Path| {
                        AbsolutePath::parse(
                            path.to_str().expect("the generated root path must be UTF-8"),
                        )
                        .expect("the generated root must be absolute")
                    };
                    let expected = [
                        Err(ArtifactCause::Io {
                            operation: "open artifact root",
                            detail: Errno::NOENT.to_string(),
                        }),
                        Err(ArtifactCause::NotDirectory { path: file.clone() }),
                        Err(ArtifactCause::WrongMode {
                            path: wide.clone(),
                            expected: 0o700,
                            actual: 0o755,
                        }),
                        Err(ArtifactCause::Symlink { path: linked.clone() }),
                        Ok(()),
                    ];

                    let actual = [&missing, &file, &wide, &linked, &owned].map(|path| {
                        ProcessArtifactExecutor::new(absolute(path), limit).map(|_| ())
                    });

                    prop_assert_eq!(actual, expected);
                }
            }
        }

        #[expect(
            clippy::expect_used,
            clippy::verbose_file_reads,
            reason = "property setup must panic on an invalid fixture and the retained descriptor, not its replaceable path, is the read authority"
        )]
        mod execute_generated {
            use crate::model::repository::{AbsolutePath, RepositoryPath};
            use crate::process::{
                ArtifactCause, ChildRequest, Error, OwnedRootIdentity, ProcessArtifactExecutor,
                StdoutCapture, tests::generated_artifact_execution,
            };
            use core::num::NonZeroU64;
            use core::ops::Range;
            use proptest::prelude::*;
            use std::fs;
            use std::io::Read as _;
            use std::os::unix::fs::PermissionsExt as _;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn preserves_every_generated_artifact_boundary_refusal_under_reordering(
                    rotation in Range::<usize> { start: 0, end: 14 },
                ) {
                    generated_artifact_execution::assert_generated_artifact_boundary_refusals(
                        rotation,
                    );
                }

                #[test]
                fn preserves_every_generated_payload(payload in "[a-z0-9]{1,32}") {
                    let directory = tempfile::tempdir().expect("the invocation root must exist");
                    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                        .expect("the invocation root must be owner-only");
                    let root = AbsolutePath::parse(
                        directory
                            .path()
                            .to_str()
                            .expect("the invocation root path must be UTF-8"),
                    )
                    .expect("the invocation root must be absolute");
                    let capability = OwnedRootIdentity::capture(root)
                        .expect("the invocation root capability must open");
                    let configured = capability
                        .create_artifact_executor()
                        .expect("the configured artifact root must open");
                    let child_root = configured.root.path;
                    let child_directory = child_root.to_string().into();
                    let output = RepositoryPath::parse("generated/outcomes.txt")
                        .expect("the generated path must parse");
                    let limit = NonZeroU64::new(64).expect("the artifact limit must be non-zero");
                    let executor = ProcessArtifactExecutor::new(child_root, limit)
                        .expect("the configured artifact root must reopen");
                    let expected = payload.clone();
                    let generated = executor.child_parent_generated_request(
                        output,
                        limit,
                        |_output| {
                            ChildRequest {
                                program: "sh".to_owned(),
                                arguments: vec![
                                    "-c".to_owned(),
                                    concat!(
                                        "mkdir -m 700 generated; umask 077; ",
                                        "printf %s \"$1\" > generated/outcomes.txt",
                                    )
                                    .to_owned(),
                                    "rust-test-isolator".to_owned(),
                                    payload,
                                ],
                                directory: child_directory,
                                environment: Vec::new(),
                                stdout_capture: StdoutCapture::Diagnostic,
                            }
                        },
                    );

                    let outcome = executor.execute_generated(generated);

                    let result = outcome.expect("the generated child must complete");
                    let mut reader = result
                        .artifact()
                        .reader()
                        .try_clone()
                        .expect("the generated artifact reader must clone");
                    let mut actual = String::new();
                    reader
                        .read_to_string(&mut actual)
                        .expect("the generated artifact must remain readable");
                    let expected_bytes = u64::try_from(expected.len())
                        .expect("the bounded generated payload length must fit u64");
                    prop_assert_eq!(result.artifact().total_bytes(), expected_bytes);
                    prop_assert_eq!(actual, expected);
                }

                #[test]
                fn reuses_every_generated_parent_name(
                    parent in "[a-z][a-z0-9]{0,15}",
                    payload in "[a-z0-9]{1,32}",
                ) {
                    let directory = tempfile::tempdir().expect("the invocation root must exist");
                    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                        .expect("the invocation root must be owner-only");
                    let root = AbsolutePath::parse(
                        directory
                            .path()
                            .to_str()
                            .expect("the invocation root path must be UTF-8"),
                    )
                    .expect("the invocation root must be absolute");
                    let limit = NonZeroU64::new(128).expect("the artifact limit must be non-zero");
                    let executor = ProcessArtifactExecutor::new(root, limit)
                        .expect("the artifact root must open");
                    let first_path = format!("{parent}/first.txt");
                    let first_script = format!("umask 077; printf seed > {first_path}");
                    let first = executor.generated_request(
                        ChildRequest {
                            program: "sh".to_owned(),
                            arguments: vec!["-c".to_owned(), first_script],
                            directory: directory.path().to_path_buf(),
                            environment: Vec::new(),
                            stdout_capture: StdoutCapture::Diagnostic,
                        },
                        RepositoryPath::parse(&first_path)
                            .expect("the first generated path must parse"),
                        limit,
                    );
                    executor
                        .execute_generated(first)
                        .expect("the first execution must own its parent");
                    let second_path = format!("{parent}/second.txt");
                    let second_script = format!(
                        "umask 077; printf %s \"$1\" > {second_path}"
                    );
                    let expected = payload.clone();
                    let second = executor.generated_request(
                        ChildRequest {
                            program: "sh".to_owned(),
                            arguments: vec![
                                "-c".to_owned(),
                                second_script,
                                "rust-test-isolator".to_owned(),
                                payload,
                            ],
                            directory: directory.path().to_path_buf(),
                            environment: Vec::new(),
                            stdout_capture: StdoutCapture::Diagnostic,
                        },
                        RepositoryPath::parse(&second_path)
                            .expect("the second generated path must parse"),
                        limit,
                    );

                    let outcome = executor.execute_generated(second);

                    let result = outcome.expect("the owned generated parent must reopen");

                    let expected_bytes = u64::try_from(expected.len())
                        .expect("the bounded generated payload length must fit u64");
                    prop_assert_eq!(result.artifact().total_bytes(), expected_bytes);
                    prop_assert!(directory.path().join(first_path).is_file());
                    prop_assert!(directory.path().join(second_path).is_file());
                }

                #[test]
                fn refuses_every_non_directory_parent_name(
                    parent in "[a-z][a-z0-9]{0,15}",
                ) {
                    let directory = tempfile::tempdir().expect("the invocation root must exist");
                    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                        .expect("the invocation root must be owner-only");
                    fs::write(directory.path().join(&parent), b"not a directory")
                        .expect("the blocking file must exist");
                    let root = AbsolutePath::parse(
                        directory
                            .path()
                            .to_str()
                            .expect("the invocation root path must be UTF-8"),
                    )
                    .expect("the invocation root must be absolute");
                    let limit = NonZeroU64::new(128).expect("the artifact limit must be non-zero");
                    let executor = ProcessArtifactExecutor::new(root, limit)
                        .expect("the artifact root must open");
                    let output = format!("{parent}/outcomes.json");
                    let generated = executor.generated_request(
                        ChildRequest {
                            program: "true".to_owned(),
                            arguments: Vec::new(),
                            directory: directory.path().to_path_buf(),
                            environment: Vec::new(),
                            stdout_capture: StdoutCapture::Diagnostic,
                        },
                        RepositoryPath::parse(&output)
                            .expect("the blocked generated path must parse"),
                        limit,
                    );

                    let outcome = executor.execute_generated(generated);

                    let error = outcome.expect_err("a file parent must refuse before spawn");

                    let is_not_directory = matches!(
                        error,
                        Error::GeneratedArtifactSetup {
                            cause: ArtifactCause::NotDirectory { .. },
                            ..
                        }
                    );
                    prop_assert!(is_not_directory);
                }
            }
        }

        mod artifact_executor {
            mod execute_artifact {
                use crate::process::tests::artifact_creation;
                use core::ops::Range;
                use proptest::prelude::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(8))]

                    #[test]
                    fn preserves_every_filesystem_boundary_refusal_under_reordering(
                        rotation in Range::<usize> { start: 0, end: 14 },
                    ) {
                        artifact_creation::assert_artifact_execution_boundary_refusals(rotation);
                    }
                }
            }
        }
    }

    #[cfg(not(unix))]
    mod owned_root_identity {
        #[expect(
            clippy::expect_used,
            reason = "generated canonical paths are a property-test fixture invariant"
        )]
        mod capture {
            use crate::model::repository::AbsolutePath;
            use crate::process::OwnedRootIdentity;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn preserves_every_generated_canonical_path(
                    leaf in "[a-z][a-z0-9]{0,15}"
                ) {
                    let expected = AbsolutePath::parse(&format!("/owned/{leaf}"))
                        .expect("the generated portable root path must be absolute");

                    let captured = OwnedRootIdentity::capture(expected.clone());

                    prop_assert_eq!(
                        captured.map(|identity| identity.path().clone()),
                        Ok(expected)
                    );
                }
            }
        }
    }
}
