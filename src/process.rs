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
use crate::model::repository::{AbsolutePath, RepositoryPath};
use crate::model::task::{
    self, Capture, FailedExit, MAX_CAPTURE_BYTES, MAX_STRUCTURED_CAPTURE_BYTES, Observation,
};
use core::error;
use core::fmt;
use core::num::{NonZeroU8, NonZeroU64};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;

/// The exit code of a child that succeeded.
const SUCCESS_CODE: i32 = 0;

/// The environment variables removed from every child so an inherited
/// value cannot redirect build output or repository access.
pub const REMOVED_VARIABLES: [&str; 7] = [
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_RESOLVER_LOCKFILE_PATH",
    "GIT_DIR",
    "GIT_INDEX_FILE",
    "GIT_WORK_TREE",
    "RUSTC_WORKSPACE_WRAPPER",
];

/// The environment that confines Cargo build and lock artifacts to one owned
/// target directory.
#[inline]
#[must_use]
pub(crate) fn cargo_environment(target_directory: &Path) -> Vec<(String, String)> {
    vec![
        (
            "CARGO_TARGET_DIR".to_owned(),
            target_directory.to_string_lossy().into_owned(),
        ),
        (
            "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
            target_directory
                .join("Cargo.lock")
                .to_string_lossy()
                .into_owned(),
        ),
    ]
}

/// The shared request to stop starting new children.
///
/// Fail-fast cancellation is cooperative and explicit: the scheduler
/// requests it once, and every adapter checks it before it starts the
/// next child. A task that observes the request before spawning is
/// cancelled rather than failed, because it never produced a verdict.
#[derive(Debug, Default)]
pub struct Cancellation(AtomicBool);

impl Cancellation {
    /// A cancellation nobody has requested yet.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Requests that no further child start.
    #[inline]
    pub fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation has been requested.
    #[inline]
    #[must_use]
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// One failure while running a child process.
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
    /// Complete output could not cross the owned artifact boundary.
    ArtifactIo {
        /// The rendered child command.
        command: String,
        /// The exact owned artifact path.
        path: PathBuf,
        /// The operation that failed.
        operation: &'static str,
        /// The operating-system refusal.
        detail: String,
    },
    /// One artifact exceeded its request-specific byte limit.
    ArtifactLimit {
        /// The rendered child command.
        command: String,
        /// The exact owned artifact path.
        path: PathBuf,
        /// The configured byte limit.
        limit: u64,
        /// The attempted total, absent only on integer overflow.
        observed: Option<u64>,
    },
    /// Complete artifacts exceeded the invocation-wide byte limit.
    ArtifactAggregateLimit {
        /// The rendered child command.
        command: String,
        /// The configured aggregate byte limit.
        limit: u64,
        /// The attempted aggregate, absent only on integer overflow.
        observed: Option<u64>,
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
            Self::ArtifactIo {
                command,
                path,
                operation,
                detail,
            } => write!(
                f,
                "{command} could not {operation} complete output at {}: {detail}",
                path.display()
            ),
            Self::ArtifactLimit {
                command,
                path,
                limit,
                observed,
            } => write!(
                f,
                "{command} output for {} exceeded {limit} bytes at {}",
                path.display(),
                observed.map_or_else(|| "integer overflow".to_owned(), |value| value.to_string())
            ),
            Self::ArtifactAggregateLimit {
                command,
                limit,
                observed,
            } => write!(
                f,
                "{command} exceeded the {limit}-byte aggregate artifact budget at {}",
                observed.map_or_else(|| "integer overflow".to_owned(), |value| value.to_string())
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
            Self::ArtifactExecution { .. }
            | Self::ArtifactSetup { .. }
            | Self::ArtifactAggregateLimit { .. }
            | Self::ArtifactIo { .. }
            | Self::ArtifactLimit { .. }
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

/// One artifact path constructively confined beneath an owned root.
///
/// The root's disjointness from the repository is validated by the
/// adapter topology. This carrier preserves that root together with a
/// canonical relative path, whose type excludes empty, absolute,
/// current-directory, and parent-directory components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedArtifactPath {
    /// The invocation-owned output root.
    root: AbsolutePath,
    /// The canonical non-empty path beneath the owned root.
    relative: RepositoryPath,
    /// The joined filesystem path derived by the constructor.
    path: PathBuf,
}

impl OwnedArtifactPath {
    /// Binds one safe relative path beneath an explicit owned root.
    #[inline]
    #[must_use]
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "mutation artifact planning is a later atom")
    )]
    pub(crate) fn new(root: &AbsolutePath, relative: RepositoryPath) -> Self {
        let path = PathBuf::from(root.to_string()).join(relative.to_string());
        Self {
            root: root.clone(),
            relative,
            path,
        }
    }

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
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "process artifact execution is the next atom")
    )]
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
    /// A path component resolved to a symbolic link.
    Symlink {
        /// The exact refused component.
        path: PathBuf,
    },
}

impl fmt::Display for ArtifactCause {
    #[inline]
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
            Self::Symlink { path } => {
                write!(f, "path component {} is a symbolic link", path.display())
            }
        }
    }
}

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
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "process artifact execution is the next atom")
    )]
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
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "mutation artifact parsing is a later atom")
    )]
    reader: File,
}

impl CompleteArtifact {
    /// Records a complete artifact after bounded streaming succeeds.
    #[inline]
    #[must_use]
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "artifact execution is the next atom")
    )]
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
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "mutation artifact parsing is a later atom")
    )]
    pub(crate) const fn reader(&self) -> &File {
        &self.reader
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
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "artifact execution is the next atom")
    )]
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
}

/// The shared invocation-wide allowance for complete artifacts.
#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "process artifact execution is the next atom")
)]
struct ArtifactBudget {
    /// The greatest aggregate byte count.
    limit: NonZeroU64,
    /// Bytes reserved by complete-artifact streams so far.
    used: AtomicU64,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "process artifact execution is the next atom")
)]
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
    fn reserve(&self, bytes: u64, request: &ArtifactRequest) -> Result<(), Error> {
        let limit = self.limit.get();
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current.checked_add(bytes).filter(|next| *next <= limit)
            })
            .map(|_previous| ())
            .map_err(|current| Error::ArtifactAggregateLimit {
                command: request.child().rendered(),
                limit,
                observed: current.checked_add(bytes),
            })
    }
}

/// Streams one complete output while enforcing both artifact bounds.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "process artifact execution is the next atom")
)]
fn stream_artifact(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    request: &ArtifactRequest,
    budget: &ArtifactBudget,
) -> Result<u64, Error> {
    stream_artifact_from(reader, writer, request, budget, 0)
}

/// Streams from one already-accounted artifact total.
fn stream_artifact_from(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    request: &ArtifactRequest,
    budget: &ArtifactBudget,
    mut total: u64,
) -> Result<u64, Error> {
    let mut buffer: [u8; 16 * 1024] = [0; 16 * 1024];
    loop {
        let length = reader
            .read(&mut buffer)
            .map_err(|source| artifact_io(request, "read", &source))?;
        if length == 0 {
            break;
        }
        let (chunk, bytes) = artifact_chunk(&buffer, length, request)?;
        let observed = artifact_total(total, bytes, request)?;
        if observed > request.limit().get() {
            return Err(artifact_limit(request, Some(observed)));
        }
        budget.reserve(bytes, request)?;
        writer
            .write_all(chunk)
            .map_err(|source| artifact_io(request, "write", &source))?;
        total = observed;
    }
    writer
        .flush()
        .map_err(|source| artifact_io(request, "flush", &source))?;
    Ok(total)
}

/// Validates one reader length and converts its bounded chunk size.
fn artifact_chunk<'buffer>(
    buffer: &'buffer [u8],
    length: usize,
    request: &ArtifactRequest,
) -> Result<(&'buffer [u8], u64), Error> {
    let chunk = buffer.get(..length).ok_or_else(|| Error::ArtifactIo {
        command: request.child().rendered(),
        path: request.stdout().path().to_path_buf(),
        operation: "read",
        detail: "the reader returned more bytes than its buffer holds".to_owned(),
    })?;
    let bytes = u16::try_from(chunk.len())
        .map(u64::from)
        .map_err(|_source| artifact_limit(request, None))?;
    Ok((chunk, bytes))
}

/// Adds one bounded chunk to the exact artifact total.
fn artifact_total(total: u64, bytes: u64, request: &ArtifactRequest) -> Result<u64, Error> {
    total
        .checked_add(bytes)
        .ok_or_else(|| artifact_limit(request, None))
}

/// One request-specific artifact limit refusal.
fn artifact_limit(request: &ArtifactRequest, observed: Option<u64>) -> Error {
    Error::ArtifactLimit {
        command: request.child().rendered(),
        path: request.stdout().path().to_path_buf(),
        limit: request.limit().get(),
        observed,
    }
}

/// One path-bearing artifact input/output refusal.
fn artifact_io(request: &ArtifactRequest, operation: &'static str, source: &io::Error) -> Error {
    Error::ArtifactIo {
        command: request.child().rendered(),
        path: request.stdout().path().to_path_buf(),
        operation,
        detail: source.to_string(),
    }
}

/// Runs one real child with an explicit standard-output retention
/// bound and the ordinary diagnostic bound on standard error.
fn execute_with_stdout_limit(
    request: &ChildRequest,
    stdout_limit: usize,
) -> Result<ChildResult, Error> {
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
    let mut child = command.spawn().map_err(|source| Error::Spawn {
        command: request.rendered(),
        detail: source.to_string(),
    })?;
    drain_started_child(&mut child, request, stdout_limit)
}

/// Drains and reaps one already-started child through its required pipes.
fn drain_started_child(
    child: &mut Child,
    request: &ChildRequest,
    stdout_limit: usize,
) -> Result<ChildResult, Error> {
    let (stdout, stderr) = take_pipes(child, request)?;
    finish_child(request, drain_child(child, stdout, stderr, stdout_limit))
}

/// Takes the two handles promised by one piped command while retaining
/// ownership long enough to stop and reap a broken child invariant.
fn take_pipes(
    child: &mut Child,
    request: &ChildRequest,
) -> Result<(ChildStdout, ChildStderr), Error> {
    let Some(stdout) = child.stdout.take() else {
        return Err(fail_started_child(
            child,
            request,
            "open stdout pipe",
            "the piped child returned no standard output handle".to_owned(),
        ));
    };
    let Some(stderr) = child.stderr.take() else {
        return Err(fail_started_child(
            child,
            request,
            "open stderr pipe",
            "the piped child returned no standard error handle".to_owned(),
        ));
    };
    Ok((stdout, stderr))
}

/// One completed bounded drain reported by its owning thread.
#[derive(Debug)]
enum DrainMessage {
    /// Standard output completed.
    Stdout {
        /// Whether the drain refused its stream.
        failed: bool,
    },
    /// Standard error completed.
    Stderr {
        /// Whether the drain refused its stream.
        failed: bool,
    },
}

/// One stream refusal before a bounded capture could be built.
#[derive(Debug)]
enum DrainFailure {
    /// Reading or counting the stream failed.
    Read(String),
}

/// Both joined drains plus the reaped child state.
#[derive(Debug)]
struct DrainedChild {
    /// The standard-output drain.
    stdout: Result<Result<Capture, DrainFailure>, LifecycleFailure>,
    /// The standard-error drain.
    stderr: Result<Result<Capture, DrainFailure>, LifecycleFailure>,
    /// The reaped status or the exact wait refusal.
    status: Result<ExitStatus, LifecycleFailure>,
    /// The first lifecycle refusal outside either stream.
    lifecycle: Option<LifecycleFailure>,
}

/// One refusal while stopping, reaping, or joining the owned child.
#[derive(Debug)]
struct LifecycleFailure {
    /// The refused operation.
    operation: &'static str,
    /// The rendered failure.
    detail: String,
}

/// Drains both child pipes concurrently, then reaps and joins before
/// returning any evidence.
fn drain_child(
    child: &mut Child,
    mut stdout: impl Read + Send,
    mut stderr: impl Read + Send,
    stdout_limit: usize,
) -> DrainedChild {
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel::<DrainMessage>();
        let stdout_sender = sender.clone();
        let stdout_thread = scope.spawn(move || {
            let result = drain_capture_with_limit(&mut stdout, stdout_limit);
            drop(stdout_sender.send(DrainMessage::Stdout {
                failed: result.is_err(),
            }));
            result
        });
        let stderr_thread = scope.spawn(move || {
            let result = drain_capture(&mut stderr);
            drop(sender.send(DrainMessage::Stderr {
                failed: result.is_err(),
            }));
            result
        });

        let lifecycle = receive_drains(child, &receiver);
        let status = wait_result(child.wait(), "reap child");
        let joined_stdout =
            join_result(stdout_thread.join(), "join stdout drain", "standard-output");
        let joined_stderr =
            join_result(stderr_thread.join(), "join stderr drain", "standard-error");
        DrainedChild {
            stdout: joined_stdout,
            stderr: joined_stderr,
            status,
            lifecycle,
        }
    })
}

/// Receives both drains and requests termination on the first stream
/// refusal without choosing a race-dependent primary cause.
fn receive_drains(
    child: &mut Child,
    receiver: &mpsc::Receiver<DrainMessage>,
) -> Option<LifecycleFailure> {
    let mut lifecycle = None;
    for () in [(); 2] {
        let message = match receiver.recv() {
            Ok(message) => message,
            Err(source) => {
                record_lifecycle(
                    &mut lifecycle,
                    LifecycleFailure {
                        operation: "receive output drain",
                        detail: source.to_string(),
                    },
                );
                request_child_stop(child.kill(), &mut lifecycle);
                break;
            }
        };
        let failed = match message {
            DrainMessage::Stdout { failed } | DrainMessage::Stderr { failed } => failed,
        };
        if failed {
            request_child_stop(child.kill(), &mut lifecycle);
        }
    }
    lifecycle
}

/// Requests owned-child termination while retaining the first
/// lifecycle refusal.
fn request_child_stop(result: io::Result<()>, lifecycle: &mut Option<LifecycleFailure>) {
    if let Some(failure) = stop_failure(result, "kill child") {
        record_lifecycle(lifecycle, failure);
    }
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

/// Converts one wait result into its typed lifecycle state.
fn wait_result(
    result: io::Result<ExitStatus>,
    operation: &'static str,
) -> Result<ExitStatus, LifecycleFailure> {
    result.map_err(|source| LifecycleFailure {
        operation,
        detail: source.to_string(),
    })
}

/// Converts one scoped drain join into a typed stream state.
fn join_result(
    result: thread::Result<Result<Capture, DrainFailure>>,
    operation: &'static str,
    stream: &'static str,
) -> Result<Result<Capture, DrainFailure>, LifecycleFailure> {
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
    request: &ChildRequest,
    operation: &'static str,
    detail: String,
) -> Error {
    let stopped = stop_failure(child.kill(), "kill unpiped child");
    let reaped = wait_result(child.wait(), "reap unpiped child").err();
    let final_failure = reaped
        .or(stopped)
        .unwrap_or(LifecycleFailure { operation, detail });
    lifecycle_error(request, final_failure)
}

/// Converts joined stream evidence into the sole child result or
/// typed refusal.
fn finish_child(request: &ChildRequest, drained: DrainedChild) -> Result<ChildResult, Error> {
    let DrainedChild {
        stdout,
        stderr,
        status,
        lifecycle,
    } = drained;
    let stdout_result = stdout.map_err(|failure| lifecycle_error(request, failure))?;
    let stderr_result = stderr.map_err(|failure| lifecycle_error(request, failure))?;
    let stdout_capture = stdout_result.map_err(|failure| drain_error(request, failure, true))?;
    let stderr_capture = stderr_result.map_err(|failure| drain_error(request, failure, false))?;
    if let Some(failure) = lifecycle {
        return Err(lifecycle_error(request, failure));
    }
    let reaped_status = status.map_err(|failure| lifecycle_error(request, failure))?;
    Ok(ChildResult {
        completion: completion_of(reaped_status.code(), signal_of(reaped_status)),
        observation: Observation::captured(stdout_capture, stderr_capture),
    })
}

/// Converts one stream-specific refusal into the public child error.
fn drain_error(request: &ChildRequest, failure: DrainFailure, stdout: bool) -> Error {
    match failure {
        DrainFailure::Read(detail) if stdout => Error::ReadStdout {
            command: request.rendered(),
            detail,
        },
        DrainFailure::Read(detail) => Error::ReadStderr {
            command: request.rendered(),
            detail,
        },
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
        let length = read_length(reader.read(&mut buffer))?;
        if length == 0 {
            break;
        }
        let bytes = u64::try_from(length).unwrap_or(u64::MAX);
        total_bytes = total_bytes.checked_add(bytes).ok_or_else(|| {
            DrainFailure::Read("the stream byte count exceeded u64::MAX".to_owned())
        })?;
        let available = limit.checked_sub(retained.len()).ok_or_else(|| {
            DrainFailure::Read("the retained prefix exceeded its configured bound".to_owned())
        })?;
        let keep = available.min(length);
        let chunk = retained_chunk(&buffer, keep)?;
        retained.extend_from_slice(chunk);
    }
    Ok(capture_bytes(&retained, total_bytes, limit))
}

/// Converts one reader result into the typed drain refusal.
fn read_length(result: io::Result<usize>) -> Result<usize, DrainFailure> {
    result.map_err(|source| DrainFailure::Read(source.to_string()))
}

/// Retains only a prefix that the fixed read buffer actually holds.
fn retained_chunk(buffer: &[u8], keep: usize) -> Result<&[u8], DrainFailure> {
    buffer.get(..keep).ok_or_else(|| {
        DrainFailure::Read("the reader returned more bytes than its buffer holds".to_owned())
    })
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

    mod artifact_contract {
        use super::request;
        use crate::model::repository::{AbsolutePath, RepositoryPath};
        use crate::model::task::Observation;
        use crate::process::{
            ArtifactCause, ArtifactExecutor, ArtifactFailure, ArtifactRequest, ArtifactResult,
            ChildResult, CompleteArtifact, Completion, Error, Executor, OwnedArtifactPath,
            PartialArtifact,
        };
        use core::cell::RefCell;
        use core::num::NonZeroU64;
        use core::slice::from_ref;
        use std::fs::{self, File};
        use std::io::Read as _;
        use std::path::Path;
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
            let root = AbsolutePath::parse("/owned").expect("the owned root must parse");
            let relative = RepositoryPath::parse("lists/global.json")
                .expect("the relative artifact path must parse");
            let path = OwnedArtifactPath::new(&root, relative.clone());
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
            assert_eq!(
                request.stdout().path(),
                Path::new("/owned/lists/global.json")
            );
            assert_eq!(request.limit().get(), 16 * 1024 * 1024);
            assert_eq!(ordinary, child);
            assert_eq!(result.child(), &child);
            assert_eq!(
                result.stdout().path(),
                Path::new("/owned/lists/global.json")
            );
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
            let root =
                AbsolutePath::parse(owned.path().to_str().expect("the owned root must be UTF-8"))
                    .expect("the owned root must parse");
            let relative = RepositoryPath::parse("result.json")
                .expect("the relative artifact path must parse");
            let path = OwnedArtifactPath::new(&root, relative);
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
            let root = AbsolutePath::parse("/owned").expect("the owned root must parse");
            let path = OwnedArtifactPath::new(
                &root,
                RepositoryPath::parse("list.json").expect("the artifact path must parse"),
            );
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
            assert_eq!(failure.partial().path(), Path::new("/owned/list.json"));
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
        fn refuses_paths_that_can_escape_or_alias_the_owned_root() {
            let paths = ["", "/list.json", "../list.json", "./list.json"];

            let results = paths.map(RepositoryPath::parse);

            assert!(results.iter().all(Result::is_err));
        }
    }

    mod artifact_budget {
        use super::request;
        use crate::model::repository::{AbsolutePath, RepositoryPath};
        use crate::process::{ArtifactBudget, ArtifactRequest, Error, OwnedArtifactPath};
        use core::iter::repeat_with;
        use core::num::NonZeroU64;
        use core::sync::atomic::Ordering;
        use std::thread;

        fn artifact_request() -> ArtifactRequest {
            let root = AbsolutePath::parse("/owned").expect("the owned root must parse");
            let relative =
                RepositoryPath::parse("list.json").expect("the artifact path must parse");
            ArtifactRequest::new(
                request("cargo", &["mutants", "--list", "--json"]),
                OwnedArtifactPath::new(&root, relative),
                NonZeroU64::new(8).expect("the artifact limit is non-zero"),
            )
        }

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

            let result = budget.reserve(3, &artifact_request());

            assert_eq!(result, Ok(()));
            assert_eq!(budget.used.load(Ordering::Acquire), 7);
        }

        #[test]
        fn refuses_aggregate_overrun_without_changing_the_reservation() {
            let budget = budget(6, 4);

            let error = budget
                .reserve(3, &artifact_request())
                .expect_err("the reservation must exceed the aggregate limit");

            assert_eq!(budget.used.load(Ordering::Acquire), 4);
            assert_eq!(
                error,
                Error::ArtifactAggregateLimit {
                    command: "cargo mutants --list --json".to_owned(),
                    limit: 6,
                    observed: Some(7),
                }
            );
        }

        #[test]
        fn refuses_integer_overflow_without_changing_the_reservation() {
            let budget = budget(u64::MAX, u64::MAX);

            let error = budget
                .reserve(1, &artifact_request())
                .expect_err("the reservation must overflow");

            assert_eq!(budget.used.load(Ordering::Acquire), u64::MAX);
            assert_eq!(
                error,
                Error::ArtifactAggregateLimit {
                    command: "cargo mutants --list --json".to_owned(),
                    limit: u64::MAX,
                    observed: None,
                }
            );
        }

        #[test]
        fn concurrent_reservations_cannot_overcommit_the_shared_limit() {
            let budget = budget(8, 0);
            let request = artifact_request();

            let results = thread::scope(|scope| {
                let handles = repeat_with(|| scope.spawn(|| budget.reserve(2, &request)))
                    .take(8)
                    .collect::<Vec<_>>();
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
    #[expect(
        clippy::std_instead_of_core,
        reason = "stable Rust exposes Cursor and the I/O traits through std"
    )]
    mod artifact_stream {
        use super::request;
        use crate::model::repository::{AbsolutePath, RepositoryPath};
        use crate::process::{
            ArtifactBudget, ArtifactRequest, Error, OwnedArtifactPath, artifact_chunk,
            stream_artifact, stream_artifact_from,
        };
        use core::num::NonZeroU64;
        use core::sync::atomic::Ordering;
        use std::io::{self, Cursor, Read, Write};
        use std::path::PathBuf;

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

        fn fixture(artifact_limit: u64, aggregate_limit: u64) -> (ArtifactRequest, ArtifactBudget) {
            let root = AbsolutePath::parse("/owned").expect("the owned root must parse");
            let relative =
                RepositoryPath::parse("list.json").expect("the artifact path must parse");
            let request = ArtifactRequest::new(
                request("cargo", &["mutants", "--list", "--json"]),
                OwnedArtifactPath::new(&root, relative),
                NonZeroU64::new(artifact_limit).expect("the artifact limit is non-zero"),
            );
            let budget = ArtifactBudget::new(
                NonZeroU64::new(aggregate_limit).expect("the aggregate limit is non-zero"),
            );
            (request, budget)
        }

        #[test]
        fn preserves_complete_exact_limit_output_above_diagnostic_capture() {
            let bytes = vec![b'x'; 96 * 1024];
            let mut input = Cursor::new(&bytes);
            let mut output = Vec::new();
            let (request, budget) = fixture(96 * 1024, 96 * 1024);

            let total = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect("the exact-limit artifact must fit");

            assert_eq!(total, 96 * 1024);
            assert_eq!(output, bytes);
            assert_eq!(budget.used.load(Ordering::Acquire), 96 * 1024);
        }

        #[test]
        fn refuses_a_request_limit_crossing_before_its_write() {
            let mut input = Cursor::new(b"12345");
            let mut output = Vec::new();
            let (request, budget) = fixture(4, 32);

            let error = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect_err("the artifact must exceed its own limit");

            assert_eq!(
                error,
                Error::ArtifactLimit {
                    command: "cargo mutants --list --json".to_owned(),
                    path: PathBuf::from("/owned/list.json"),
                    limit: 4,
                    observed: Some(5),
                }
            );
            assert!(output.is_empty());
            assert_eq!(budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn refuses_an_aggregate_crossing_before_its_write() {
            let mut input = Cursor::new(b"123");
            let mut output = Vec::new();
            let (request, budget) = fixture(8, 6);
            budget.used.store(4, Ordering::Relaxed);

            let error = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect_err("the artifact must exceed the shared limit");

            assert_eq!(
                error,
                Error::ArtifactAggregateLimit {
                    command: "cargo mutants --list --json".to_owned(),
                    limit: 6,
                    observed: Some(7),
                }
            );
            assert!(output.is_empty());
            assert_eq!(budget.used.load(Ordering::Acquire), 4);
        }

        #[test]
        fn retains_the_owned_path_on_a_read_refusal() {
            let mut input = RefusingReader;
            let mut output = Vec::new();
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect_err("the read must refuse");

            assert_eq!(
                error,
                Error::ArtifactIo {
                    command: "cargo mutants --list --json".to_owned(),
                    path: PathBuf::from("/owned/list.json"),
                    operation: "read",
                    detail: "read refused".to_owned(),
                }
            );
            assert!(output.is_empty());
            assert_eq!(budget.used.load(Ordering::Acquire), 0);
        }

        #[test]
        fn retains_partial_output_when_a_short_write_then_refuses() {
            let mut input = Cursor::new(b"12345");
            let mut writer = ShortThenError::default();
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut writer, &request, &budget)
                .expect_err("the second write must refuse");

            assert_eq!(writer.output, b"123");
            assert_eq!(budget.used.load(Ordering::Acquire), 5);
            assert_eq!(
                error,
                Error::ArtifactIo {
                    command: "cargo mutants --list --json".to_owned(),
                    path: PathBuf::from("/owned/list.json"),
                    operation: "write",
                    detail: "write refused".to_owned(),
                }
            );
        }

        #[test]
        fn retains_complete_output_on_a_flush_refusal() {
            let mut input = Cursor::new(b"123");
            let mut writer = RefusingFlush::default();
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut writer, &request, &budget)
                .expect_err("the flush must refuse");

            assert_eq!(writer.output, b"123");
            assert_eq!(budget.used.load(Ordering::Acquire), 3);
            assert_eq!(
                error,
                Error::ArtifactIo {
                    command: "cargo mutants --list --json".to_owned(),
                    path: PathBuf::from("/owned/list.json"),
                    operation: "flush",
                    detail: "flush refused".to_owned(),
                }
            );
        }

        #[test]
        fn refuses_invalid_reader_lengths_with_owned_evidence() {
            let (request, _budget) = fixture(8, 8);
            let oversized: Vec<u8> = vec![0; usize::from(u16::MAX) + 1];

            let uncountable = artifact_chunk(&oversized, oversized.len(), &request)
                .expect_err("a chunk wider than the stream counter must refuse");

            assert_eq!(
                uncountable,
                Error::ArtifactLimit {
                    command: "cargo mutants --list --json".to_owned(),
                    path: PathBuf::from("/owned/list.json"),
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

            let error = stream_artifact_from(&mut input, &mut output, &request, &budget, u64::MAX)
                .expect_err("the exact artifact total must not overflow");

            assert_eq!(
                error,
                Error::ArtifactLimit {
                    command: "cargo mutants --list --json".to_owned(),
                    path: PathBuf::from("/owned/list.json"),
                    limit: 8,
                    observed: None,
                }
            );
            assert!(output.is_empty());
        }

        #[test]
        fn refuses_a_reader_length_outside_its_buffer() {
            let mut input = OversizedReader;
            let mut output = Vec::new();
            let (request, budget) = fixture(8, 8);

            let error = stream_artifact(&mut input, &mut output, &request, &budget)
                .expect_err("a reader length outside its buffer must refuse");

            assert_eq!(
                error,
                Error::ArtifactIo {
                    command: "cargo mutants --list --json".to_owned(),
                    path: PathBuf::from("/owned/list.json"),
                    operation: "read",
                    detail: "the reader returned more bytes than its buffer holds".to_owned(),
                }
            );
            assert!(output.is_empty());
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

    mod error_source {
        use super::request;
        use crate::model::repository::{AbsolutePath, RepositoryPath};
        use crate::model::task;
        use crate::model::task::Observation;
        use crate::process::{
            ArtifactCause, ArtifactFailure, ArtifactRequest, ChildResult, Completion, Error,
            OwnedArtifactPath, PartialArtifact,
        };
        use core::error::Error as _;
        use core::num::NonZeroU64;

        fn artifact_errors() -> [Error; 2] {
            let root = AbsolutePath::parse("/owned").expect("the owned root must parse");
            let path = OwnedArtifactPath::new(
                &root,
                RepositoryPath::parse("list.json").expect("the artifact path must parse"),
            );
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
        fn leaves_an_aggregate_budget_refusal_without_a_source() {
            let error = Error::ArtifactAggregateLimit {
                command: "cargo mutants --list --json".to_owned(),
                limit: 6,
                observed: Some(7),
            };

            assert!(error.source().is_none(), "a budget refusal has no source");
        }

        #[test]
        fn leaves_artifact_stream_refusals_without_a_source() {
            let errors = [
                Error::ArtifactIo {
                    command: "probe".to_owned(),
                    path: "/owned/list.json".into(),
                    operation: "write",
                    detail: "refused".to_owned(),
                },
                Error::ArtifactLimit {
                    command: "probe".to_owned(),
                    path: "/owned/list.json".into(),
                    limit: 4,
                    observed: Some(5),
                },
            ];

            assert!(errors.iter().all(|error| error.source().is_none()));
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

    mod error_display {
        use super::request;
        use crate::model::repository::{AbsolutePath, RepositoryPath};
        use crate::model::task;
        use crate::model::task::Observation;
        use crate::process::{
            ArtifactCause, ArtifactFailure, ArtifactRequest, ChildResult, Completion, Error,
            OwnedArtifactPath, PartialArtifact,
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
        fn renders_aggregate_budget_boundaries() {
            let cases = [
                (
                    Some(7),
                    "cargo mutants --list --json exceeded the 6-byte aggregate artifact budget at 7",
                ),
                (
                    None,
                    "cargo mutants --list --json exceeded the 6-byte aggregate artifact budget at integer overflow",
                ),
            ];

            for (observed, expected) in cases {
                let error = Error::ArtifactAggregateLimit {
                    command: "cargo mutants --list --json".to_owned(),
                    limit: 6,
                    observed,
                };

                assert_eq!(error.to_string(), expected);
            }
        }

        #[test]
        fn renders_artifact_stream_refusals() {
            let cases = [
                (
                    Error::ArtifactIo {
                        command: "probe".to_owned(),
                        path: "/owned/list.json".into(),
                        operation: "write",
                        detail: "refused".to_owned(),
                    },
                    "probe could not write complete output at /owned/list.json: refused",
                ),
                (
                    Error::ArtifactLimit {
                        command: "probe".to_owned(),
                        path: "/owned/list.json".into(),
                        limit: 4,
                        observed: Some(5),
                    },
                    "probe output for /owned/list.json exceeded 4 bytes at 5",
                ),
                (
                    Error::ArtifactLimit {
                        command: "probe".to_owned(),
                        path: "/owned/list.json".into(),
                        limit: 4,
                        observed: None,
                    },
                    "probe output for /owned/list.json exceeded 4 bytes at integer overflow",
                ),
            ];

            for (error, expected) in cases {
                assert_eq!(error.to_string(), expected);
            }
        }

        #[test]
        fn renders_every_closed_artifact_cause() {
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
            ];

            for (cause, expected) in cases {
                assert_eq!(cause.to_string(), expected);
            }
        }

        #[test]
        fn distinguishes_setup_from_reaped_execution_refusals() {
            let root = AbsolutePath::parse("/owned").expect("the owned root must parse");
            let path = OwnedArtifactPath::new(
                &root,
                RepositoryPath::parse("list.json").expect("the artifact path must parse"),
            );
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
                "cargo mutants --list --json could not prepare complete output at /owned/list.json: write failed: refused"
            );
            assert_eq!(
                execution.to_string(),
                "cargo mutants --list --json left 9 partial bytes at /owned/list.json: write failed: refused"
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
        use crate::process::{
            ChildRequest, ChildResult, Completion, DrainFailure, DrainedChild, Error,
            Executor as _, LifecycleFailure, ProcessExecutor, StdoutCapture, drain_capture,
            drain_capture_from, drain_child, drain_started_child, finish_child, record_lifecycle,
            request_child_stop, wait_result,
        };
        use core::num::NonZeroU8;
        use std::env;
        use std::io::{self, Read};
        use std::process::{Command, ExitStatus, Stdio};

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
                status: Ok(success_status()),
                lifecycle: None,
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
        fn refuses_a_started_child_missing_its_stdout_pipe() {
            let probe = request("true", &[]);
            let mut child = Command::new("true")
                .spawn()
                .expect("the child witness must start");

            let error = drain_started_child(&mut child, &probe, MAX_CAPTURE_BYTES)
                .expect_err("a missing stdout pipe must refuse");

            assert!(
                matches!(
                    error,
                    Error::Lifecycle {
                        operation: "open stdout pipe",
                        ..
                    }
                ),
                "unexpected refusal: {error}"
            );
        }

        #[test]
        fn refuses_a_started_child_missing_its_stderr_pipe() {
            let probe = request("true", &[]);
            let mut child = Command::new("true")
                .stdout(Stdio::piped())
                .spawn()
                .expect("the child witness must start");

            let error = drain_started_child(&mut child, &probe, MAX_CAPTURE_BYTES)
                .expect_err("a missing stderr pipe must refuse");

            assert!(
                matches!(
                    error,
                    Error::Lifecycle {
                        operation: "open stderr pipe",
                        ..
                    }
                ),
                "unexpected refusal: {error}"
            );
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
        fn ignores_an_already_dead_child_stop_result() {
            let mut lifecycle = None;

            request_child_stop(
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the child already exited",
                )),
                &mut lifecycle,
            );

            assert!(
                lifecycle.is_none(),
                "an already-dead child needs no second stop"
            );
        }

        #[test]
        fn records_a_non_terminal_child_stop_refusal() {
            let mut lifecycle = None;

            request_child_stop(
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the stop witness refused",
                )),
                &mut lifecycle,
            );

            let failure = lifecycle.expect("a non-terminal stop refusal must remain");
            assert_eq!(failure.operation, "kill child");
            assert_eq!(failure.detail, "the stop witness refused");
        }

        #[test]
        fn records_a_wait_refusal() {
            let failure = wait_result(
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the wait witness refused",
                )),
                "reap child",
            )
            .expect_err("a wait refusal must remain");

            assert_eq!(failure.operation, "reap child");
            assert_eq!(failure.detail, "the wait witness refused");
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
            drained.stdout = Err(LifecycleFailure {
                operation: "join stdout drain",
                detail: "the stdout witness refused".to_owned(),
            });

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
            drained.stderr = Err(LifecycleFailure {
                operation: "join stderr drain",
                detail: "the stderr witness refused".to_owned(),
            });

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
            drained.stdout = Ok(Err(DrainFailure::Read("stdout refused".to_owned())));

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
            drained.stderr = Ok(Err(DrainFailure::Read("stderr refused".to_owned())));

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
        fn reports_a_reap_refusal() {
            let mut drained = successful_drained_child();
            drained.status = Err(LifecycleFailure {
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

            assert!(matches!(error, DrainFailure::Read(_)));
        }

        #[test]
        fn refuses_a_stream_total_above_u64() {
            let error = drain_capture_from(&mut io::Cursor::new(b"x"), Vec::new(), u64::MAX)
                .expect_err("an overflowing total must refuse");

            assert!(matches!(error, DrainFailure::Read(_)));
        }

        #[test]
        fn refuses_a_retained_prefix_above_its_bound() {
            let retained = vec![b'x'; MAX_CAPTURE_BYTES.wrapping_add(1)];
            let total = u64::try_from(retained.len()).expect("the retained size must fit u64");

            let error = drain_capture_from(&mut io::Cursor::new(b"x"), retained, total)
                .expect_err("an oversized retained prefix must refuse");

            assert!(matches!(error, DrainFailure::Read(_)));
        }

        #[test]
        fn refuses_a_reader_length_above_its_buffer() {
            let error = drain_capture(&mut OversizedReader)
                .expect_err("a contract-breaking reader must refuse");

            assert!(matches!(error, DrainFailure::Read(_)));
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
                observation: Observation::captured(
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
                .execute(&request("sh", &["-c", "kill -TERM $$"]))
                .expect("the child must run");

            assert_eq!(
                result.completion,
                Completion::Failed {
                    exit: FailedExit::Signal {
                        signal: NonZeroU8::new(15).expect("SIGTERM must be non-zero"),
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
