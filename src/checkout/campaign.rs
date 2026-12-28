//! Observe and acknowledge the in-place runner's source writes.
use core::str;
use rustix::{fs::OFlags, io::Errno, process::Signal};
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Error, ErrorKind};
use std::io::{Read as _, Seek as _, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::{Checkout, CheckoutError, Edit, error, git};

/// Install the process-local cancellation hook before starting the watcher.
pub(super) fn arm_interrupts() -> Result<&'static AtomicBool, String> {
    /// A signal latches process-wide cancellation for every observer.
    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    /// Register the OS handler exactly once.
    static HANDLER: OnceLock<Result<(), String>> = OnceLock::new();
    HANDLER
        .get_or_init(|| {
            ctrlc::set_handler(|| INTERRUPTED.store(true, Ordering::Release)).map_err(error)
        })
        .clone()?;
    Ok(&INTERRUPTED)
}

/// Return an incomplete outcome when a terminal or supervisor cancels the run.
pub(super) fn interruption() -> Result<(), String> {
    if arm_interrupts()?.load(Ordering::Acquire) {
        Err(String::from("incomplete: RTI interrupted"))
    } else {
        Ok(())
    }
}

/// Environment variable passed to the runner and lifecycle executable.
pub const LIFECYCLE_SOCKET: &str = "RTI_LIFECYCLE_SOCKET";
/// Overall request budget and maximum idle interval waiting for an acknowledgement.
const MESSAGE_TIMEOUT_SECONDS: u64 = 30;
/// Maximum bytes retained from one lifecycle request or response.
const MESSAGE_LIMIT: u64 = 0x0001_0000;
/// Ordered callback names supported by the pinned runner.
const PHASES: [&str; 4] = ["prepare", "applied", "restoring", "restored"];

/// Forward a native lifecycle invocation to its supervising RTI process.
#[inline]
pub fn lifecycle_callback<Args>(
    socket: Option<OsString>,
    mut args: Args,
) -> Option<Result<(), CheckoutError>>
where
    Args: Iterator<Item = String>,
{
    let address = socket?;
    let phase = args.next()?;
    if !PHASES.contains(&phase.as_str()) {
        return None;
    }
    Some((|| {
        let id = args.next().ok_or(CheckoutError::LifecycleMissingMutantId)?;
        if args.next().is_some() {
            return Err(CheckoutError::LifecycleUnexpectedArgs);
        }
        let stream = UnixStream::connect(address)?;
        serde_json::to_writer(&stream, &[phase, id])?;
        stream.shutdown(Shutdown::Write)?;
        let mut response = String::new();
        // Allow both five-second filesystem fences before declaring the peer idle.
        stream.set_read_timeout(Some(Duration::from_secs(MESSAGE_TIMEOUT_SECONDS)))?;
        stream.take(MESSAGE_LIMIT).read_to_string(&mut response)?;
        if response == "ok" {
            Ok(())
        } else {
            Err(CheckoutError::LifecycleNotAcknowledged { response })
        }
    })())
}

vstd::prelude::verus! {
/// Current access permission on the single mutated file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Await the exact replacement after authorizing its write.
    Applying,
    /// All source writes are forbidden while the oracle runs.
    Checking,
    /// Await the exact original after authorizing restoration.
    Restoring,
}

/// Callback made by the runner once one mutation is active.
#[derive(Clone, Copy)]
enum Milestone {
    /// Runner applied the mutation before checking it.
    Applied,
    /// Runner requests permission to restore the checked source.
    Restoring,
    /// Runner finished restoring the saved source.
    Restored,
}

/// The captured source image required by a check.
#[derive(Clone, Copy)]
enum SourceImage {
    /// Only the original bytes are valid.
    Original,
    /// Only the active mutant bytes are valid.
    Mutated,
    /// Either known image is valid on an incomplete runner exit.
    EitherKnown,
}

impl Phase {
    /// Accept only the next milestone, with the byte image it must confirm before updating state.
    const fn advance(
        self,
        milestone: Milestone,
    ) -> (transition: Option<(SourceImage, Option<Self>)>)
        ensures
            transition == match (self, milestone) {
                (Self::Applying, Milestone::Applied) => Some((SourceImage::Mutated, Some(Self::Checking))),
                (Self::Checking, Milestone::Restoring) => Some((SourceImage::Mutated, Some(Self::Restoring))),
                (Self::Restoring, Milestone::Restored) => Some((SourceImage::Original, None)),
                _ => None,
            },
    {
        match (self, milestone) {
            (Self::Applying, Milestone::Applied) => Some((SourceImage::Mutated, Some(Self::Checking))),
            (Self::Checking, Milestone::Restoring) => Some((SourceImage::Mutated, Some(Self::Restoring))),
            (Self::Restoring, Milestone::Restored) => Some((SourceImage::Original, None)),
            _ => None,
        }
    }

    /// Is the live source required to retain the applied mutation throughout the oracle?
    const fn checking(self) -> (read_only: bool)
        ensures read_only == (self is Checking),
    {
        match self {
            Self::Checking => true,
            Self::Applying | Self::Restoring => false,
        }
    }
}
}

/// Complete original and mutant bytes for the currently authorized edit.
struct Active<'source> {
    /// Mutation identity, path and expected replaced span.
    edit: &'source Edit,
    /// Device and inode of the source file before its first in-place write.
    identity: (u64, u64),
    /// Entire source file as captured before execution.
    original: Vec<u8>,
    /// Entire source file after the one authorized edit.
    mutated: Vec<u8>,
    /// Next allowed write or read-only oracle step.
    phase: Phase,
}

impl Active<'_> {
    /// Permit writes only within the explicit apply and restore intervals.
    fn access(&self) -> super::watch::Access<'_> {
        if self.phase.checking() {
            super::watch::Access::Checking(self.edit.path.as_path(), &self.mutated)
        } else {
            super::watch::Access::Write(self.edit.path.as_path())
        }
    }

    /// Restore through the checked inode after the runner and its group have stopped.
    fn restore_active(&self, checkout: &Checkout) -> Result<(), String> {
        use std::io::SeekFrom;
        use std::os::unix::fs::OpenOptionsExt as _;
        let state = Self::open_recovery_directory(checkout.root())?;
        let _lock = state.as_ref().map(Self::lock_recovery).transpose()?;
        let path = checkout.root().join(&self.edit.path);
        if path.canonicalize().map_err(error)? != path {
            return Err(String::from("recovery source path changed"));
        }
        let flags = OFlags::NOFOLLOW.union(OFlags::NONBLOCK);
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags.bits().cast_signed())
            .open(&path)
            .map_err(error)?;
        if !self.check_recovery_file(&mut file, &path)? {
            file.seek(SeekFrom::Start(0)).map_err(error)?;
            file.write_all(&self.original).map_err(error)?;
            file.set_len(u64::try_from(self.original.len()).map_err(error)?)
                .map_err(error)?;
        }
        file.sync_all().map_err(error)?;
        self.confirm(checkout, SourceImage::Original, "after recovery")?;
        if let Some(directory) = state {
            self.clear_recovery_record(checkout, &directory)?;
        }
        Ok(())
    }

    /// Open the runner state relative to physical directory descriptors.
    fn open_recovery_directory(root: &Path) -> Result<Option<File>, String> {
        use rustix::fs::{CWD, Mode, openat};
        let flags = OFlags::RDONLY
            .union(OFlags::DIRECTORY)
            .union(OFlags::NOFOLLOW)
            .union(OFlags::CLOEXEC);
        let checkout = openat(CWD, root, flags, Mode::empty()).map_err(error)?;
        let target = match openat(checkout, "target", flags, Mode::empty()) {
            Ok(target) => target,
            Err(Errno::NOENT) => return Ok(None),
            Err(cause) => return Err(error(cause)),
        };
        match openat(target, "verus-mutants", flags, Mode::empty()) {
            Ok(state) => Ok(Some(File::from(state))),
            Err(Errno::NOENT) => Ok(None),
            Err(cause) => Err(error(cause)),
        }
    }

    /// Hold the runner lock across the entire recovery whenever its state exists.
    fn lock_recovery(state: &File) -> Result<File, String> {
        let name = "in-place.lock";
        let lock = Self::open_recovery_descriptor(state, name, OFlags::RDWR.union(OFlags::CREATE))
            .map_err(error)?;
        lock.try_lock().map_err(error)?;
        Self::confirm_recovery_descriptor(state, name, &lock)?;
        Ok(lock)
    }

    /// Open only a regular runner state file.
    fn open_recovery_descriptor(state: &File, name: &str, access: OFlags) -> Result<File, Errno> {
        use rustix::fs::{FileType, Mode, fstat, openat};
        let flags = access
            .union(OFlags::NOFOLLOW)
            .union(OFlags::NONBLOCK)
            .union(OFlags::CLOEXEC);
        let file = File::from(openat(state, name, flags, Mode::RUSR.union(Mode::WUSR))?);
        if FileType::from_raw_mode(fstat(&file)?.st_mode) != FileType::RegularFile {
            return Err(Errno::INVAL);
        }
        Ok(file)
    }

    /// Check a runner state entry against the descriptor previously opened.
    fn confirm_recovery_descriptor(state: &File, name: &str, file: &File) -> Result<(), String> {
        use rustix::fs::{AtFlags, fstat, statat};
        let opened = fstat(file).map_err(error)?;
        let current = statat(state, name, AtFlags::SYMLINK_NOFOLLOW).map_err(error)?;
        if (opened.st_dev, opened.st_ino) != (current.st_dev, current.st_ino) {
            return Err(format!("recovery entry {name} changed"));
        }
        Ok(())
    }

    /// Clear only the pinned runner's record for the source we have restored.
    fn clear_recovery_record(&self, checkout: &Checkout, state: &File) -> Result<(), String> {
        use rustix::fs::{AtFlags, unlinkat};
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Record {
            file: PathBuf,
            original: String,
        }
        let record = "in-place-original.json";
        let backup = match Self::open_recovery_descriptor(state, record, OFlags::RDONLY) {
            Ok(backup) => backup,
            Err(Errno::NOENT) => return Ok(()),
            Err(cause) => return Err(error(cause)),
        };
        // A JSON escape can use six bytes per source byte. Allow space for
        // field names, punctuation, and incidental whitespace.
        let limit = self
            .original
            .len()
            .checked_add(self.edit.path.as_inner().len())
            .and_then(|bytes| bytes.checked_mul(6))
            .and_then(|bytes| bytes.checked_add(128))
            .and_then(|bytes| u64::try_from(bytes).ok())
            .ok_or("recovery record length overflow")?;
        let read_limit = limit
            .checked_add(1)
            .ok_or("recovery record length overflow")?;
        let mut bytes = Vec::new();
        (&backup)
            .take(read_limit)
            .read_to_end(&mut bytes)
            .map_err(error)?;
        if u64::try_from(bytes.len()).map_err(error)? > limit {
            return Err(String::from("recovery record exceeds its size bound"));
        }
        // Serde also permits positional arrays for structs. The runner emits an object.
        if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err(String::from("expected a recovery record object"));
        }
        let document: Record = serde_json::from_slice(&bytes).map_err(error)?;
        if document.file != self.edit.path.as_path()
            || document.original.as_bytes() != self.original
        {
            return Err(String::from(
                "recovery record does not match the restored source",
            ));
        }
        self.confirm(
            checkout,
            SourceImage::Original,
            "before clearing recovery record",
        )?;
        Self::confirm_recovery_descriptor(state, record, &backup)?;
        unlinkat(state, record, AtFlags::empty()).map_err(error)
    }

    /// Indicate whether a matching descriptor already contains the original image.
    fn check_recovery_file(&self, file: &mut File, path: &Path) -> Result<bool, String> {
        let metadata = file.metadata().map_err(error)?;
        let extent = self.original.len().max(self.mutated.len());
        let limit = u64::try_from(extent).map_err(error)?;
        let changed = || format!("source changed before recovery at {}", path.display());
        if !metadata.is_file()
            || (metadata.dev(), metadata.ino()) != self.identity
            || metadata.len() > limit
        {
            return Err(changed());
        }
        let mut bytes = Vec::new();
        let read_limit = limit
            .checked_add(1)
            .ok_or("recovery source length overflow")?;
        file.take(read_limit)
            .read_to_end(&mut bytes)
            .map_err(error)?;
        if bytes != self.mutated && bytes != self.original {
            return Err(changed());
        }
        Ok(bytes == self.original)
    }

    /// Validate the captured identity and source bytes, with an optional exact phase expectation.
    fn confirm(
        &self,
        checkout: &Checkout,
        expected: SourceImage,
        step: &str,
    ) -> Result<fs::Metadata, String> {
        let file = checkout.root().join(&self.edit.path);
        let read_error = |cause: Error| {
            if cause.kind() == ErrorKind::NotFound {
                checkout.watch.superseded(format!(
                    "superseded: source path {} disappeared during {step}",
                    self.edit.path
                ))
            } else if matches!(
                cause.kind(),
                ErrorKind::NotADirectory | ErrorKind::IsADirectory
            ) || cause.raw_os_error() == Some(Errno::LOOP.raw_os_error())
            {
                checkout.watch.superseded(format!(
                    "superseded: source path {} changed during {step}: {cause}",
                    self.edit.path
                ))
            } else {
                error(cause)
            }
        };
        let metadata = fs::symlink_metadata(&file).map_err(read_error)?;
        let identity = (metadata.dev(), metadata.ino());
        if !metadata.is_file()
            || identity != self.identity
            || file.canonicalize().map_err(read_error)? != file
        {
            return Err(checkout.watch.superseded(format!(
                "superseded: {} ceased to be a regular source file",
                file.display()
            )));
        }
        let actual = fs::read(&file).map_err(read_error)?;
        let foreign = actual != self.original && actual != self.mutated;
        let matches = match expected {
            SourceImage::Original => actual == self.original,
            SourceImage::Mutated => actual == self.mutated,
            SourceImage::EitherKnown => !foreign,
        };
        if !matches {
            let detail = format!(
                "{step} bytes differ for {} at {}",
                self.edit.id, self.edit.path,
            );
            if foreign {
                return Err(checkout.watch.superseded(format!("superseded: {detail}")));
            }
            return Err(format!("incomplete: {detail}"));
        }
        Ok(metadata)
    }
}

/// Check the listed span against the captured source before authorizing mutation.
fn prepared<'source>(checkout: &Checkout, edit: &'source Edit) -> Result<Active<'source>, String> {
    let original = git::blob(checkout.root(), checkout.tree(), edit.path.as_path())?
        .ok_or("missing captured source for mutation")?;
    let range = edit.substitution.span().range();
    if original.get(range.clone()) != Some(edit.substitution.original().as_slice()) {
        return Err(format!("invalid edit span or bytes for {}", edit.id));
    }
    let mut mutated = original.clone();
    mutated.splice(range, edit.substitution.replacement().iter().copied());
    let metadata = fs::symlink_metadata(checkout.root().join(&edit.path)).map_err(error)?;
    let active = Active {
        edit,
        identity: (metadata.dev(), metadata.ino()),
        original,
        mutated,
        phase: Phase::Applying,
    };
    active.confirm(checkout, SourceImage::Original, "before apply")?;
    Ok(active)
}

/// Supervise each requested ID exactly once through complete restoration.
struct Campaign<'source> {
    /// Source snapshot and live filesystem event stream.
    checkout: &'source Checkout,
    /// Selected mutations whose preparation has yet to be acknowledged.
    pending: BTreeMap<&'source str, &'source Edit>,
    /// Single mutation authorized to occupy the live checkout.
    active: Option<Active<'source>>,
    /// Optional journal shared with the native execution results.
    journal: Option<crate::Journal>,
}

/// Outcome of supervising a child process against the watcher, lifecycle socket, and optional deadline.
#[derive(Debug)]
enum SuperviseOutcome {
    /// Child process exited before any deadline elapsed.
    Exited,
    /// Optional execution deadline elapsed before the child exited.
    TimedOut,
}

impl Campaign<'_> {
    /// Validate one transition before acknowledging it to the runner.
    fn observe(&mut self, phase: &str, id: &str) -> Result<(), String> {
        self.checkout
            .watch
            .boundary(self.active.as_ref().map(Active::access))?;
        let file = match phase {
            "prepare" if self.active.is_none() => {
                let edit = self
                    .pending
                    .remove(id)
                    .ok_or_else(|| format!("unexpected or repeated mutant ID {id}"))?;
                self.active = Some(prepared(self.checkout, edit)?);
                edit.path.as_path()
            }
            _ => {
                let active = self
                    .active
                    .as_mut()
                    .filter(|active| active.edit.id.as_inner() == id)
                    .ok_or_else(|| format!("unexpected {phase} for {id}"))?;
                let file = active.edit.path.as_path();
                let milestone = match phase {
                    "applied" => Milestone::Applied,
                    "restoring" => Milestone::Restoring,
                    "restored" => Milestone::Restored,
                    _ => return Err(format!("out-of-order {phase} for {id}")),
                };
                let (expected, next) = active
                    .phase
                    .advance(milestone)
                    .ok_or_else(|| format!("out-of-order {phase} for {id}"))?;
                let verified = active.confirm(self.checkout, expected, phase)?;
                if matches!(milestone, Milestone::Applied | Milestone::Restored) {
                    self.checkout.watch.confirm_write(file, &verified);
                }
                if let Some(phase_after_confirmation) = next {
                    active.phase = phase_after_confirmation;
                } else {
                    self.active = None;
                }
                file
            }
        };
        if let Some(log) = &self.journal {
            log.record(phase, Some(id), &serde_json::json!({"path":file}))
                .map_err(error)?;
        }
        Ok(())
    }

    /// Receive one synchronous callback from the private Unix socket.
    fn serve(&mut self, mut stream: UnixStream) -> Result<(), String> {
        // BSD accepted sockets inherit the listener's nonblocking status. A
        // callback may connect before its request bytes reach the socket.
        stream.set_nonblocking(false).map_err(error)?;
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .map_err(error)?;
        let mut input = (&stream).take(MESSAGE_LIMIT);
        let mut message = Vec::new();
        let mut chunk = [0; 4096];
        let began = Instant::now();
        loop {
            self.checkout
                .watch
                .check(self.active.as_ref().map(Active::access))?;
            Duration::from_secs(MESSAGE_TIMEOUT_SECONDS)
                .checked_sub(began.elapsed())
                .ok_or("incomplete: lifecycle request deadline elapsed")?;
            match input.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => message.extend(chunk.iter().take(count)),
                Err(err) => {
                    if !matches!(
                        err.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) {
                        return Err(format!("reading lifecycle callback: {err}"));
                    }
                }
            }
        }
        let [phase, id]: [String; 2] = serde_json::from_slice(&message).map_err(error)?;
        match self.observe(&phase, &id) {
            Ok(()) => stream.write_all(b"ok").map_err(error),
            Err(err) => {
                let _sent = stream.write_all(err.as_bytes());
                Err(err)
            }
        }
    }

    /// Continuously process filesystem events and source lifecycle callbacks.
    fn supervise(
        &mut self,
        listener: &UnixListener,
        child: &Child,
        budget: Option<TimeoutBudget>,
        progress_file: Option<&fs::File>,
    ) -> Result<SuperviseOutcome, String> {
        let now = Instant::now();
        let hard_deadline = budget.and_then(|limit| now.checked_add(limit.hard));
        let mut idle_deadline = budget.and_then(|limit| now.checked_add(limit.idle));
        let mut last_bytes = progress_file
            .and_then(|file| file.metadata().ok())
            .map_or(0, |meta| meta.len());
        loop {
            self.checkout
                .watch
                .check(self.active.as_ref().map(Active::access))?;
            match listener.accept() {
                Ok((stream, _)) => self.serve(stream)?,
                Err(err) if err.kind() == ErrorKind::WouldBlock => (),
                Err(err) => return Err(error(err)),
            }
            if exited(child)? {
                return Ok(SuperviseOutcome::Exited);
            }
            if let (Some(limit), Some(file)) = (budget, progress_file)
                && let Ok(meta) = file.metadata()
                && meta.len() > last_bytes
            {
                last_bytes = meta.len();
                idle_deadline = Instant::now().checked_add(limit.idle);
            }
            let current = Instant::now();
            if hard_deadline.is_some_and(|limit| current >= limit)
                || idle_deadline.is_some_and(|limit| current >= limit)
            {
                return Ok(SuperviseOutcome::TimedOut);
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Observe exit without releasing the PID that identifies the runner's group.
fn exited(child: &Child) -> Result<bool, String> {
    use rustix::io::retry_on_intr;
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let options = WaitIdOptions::EXITED
        .union(WaitIdOptions::NOHANG)
        .union(WaitIdOptions::NOWAIT);
    retry_on_intr(|| waitid(WaitId::Pid(Pid::from_child(child)), options))
        .map(|event| event.is_some())
        .map_err(error)
}

/// Give the fork time to forward SIGTERM to its independently supervised oracles.
fn stop(child: &Child) {
    let _graceful = signal(child, Signal::TERM);
    let started = Instant::now();
    while Duration::from_secs(12)
        .checked_sub(started.elapsed())
        .is_some()
    {
        if !matches!(exited(child), Ok(false)) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Send the last signal while the leader's PID is reserved, then reap it.
fn reap(child: &mut Child) -> Result<ExitStatus, String> {
    let group = signal(child, Signal::KILL);
    if group.is_err() {
        child.kill().map_err(error)?;
    }
    let status = child.wait().map_err(error)?;
    group.map(|()| status)
}

/// Send a signal while the unreaped child still reserves the process-group ID.
fn signal(child: &Child, signal: Signal) -> Result<(), String> {
    use rustix::io::{Errno, retry_on_intr};
    use rustix::process::{Pid, kill_process_group};
    match retry_on_intr(|| kill_process_group(Pid::from_child(child), signal)) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(Errno::PERM) => only_zombies(child.id())?
            .then_some(())
            .ok_or_else(|| format!("could not signal runner process group: {}", Errno::PERM)),
        Err(err) => Err(format!("could not signal runner process group: {err}")),
    }
}

/// Check whether a process group contains only unreaped zombies.
fn only_zombies(group: u32) -> Result<bool, String> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pgid=,state="])
        .output()
        .map_err(error)?;
    if !output.status.success() {
        return Err(format!(
            "could not inspect runner process group: {}",
            output.status
        ));
    }
    let rows = str::from_utf8(&output.stdout).map_err(error)?;
    let mut observed = false;
    for row in rows.lines() {
        let mut columns = row.split_whitespace();
        let id = columns
            .next()
            .ok_or("missing process group")?
            .parse::<u32>()
            .map_err(error)?;
        let state = columns.next().ok_or("missing process state")?;
        if id == group {
            if !state.starts_with('Z') {
                return Ok(false);
            }
            observed = true;
        }
    }
    Ok(observed)
}

/// Collect captured output after the process exits.
#[expect(
    clippy::verbose_file_reads,
    reason = "child streams are captured as anonymous temporary files"
)]
fn bytes(mut file: File) -> Result<Vec<u8>, String> {
    file.rewind().map_err(error)?;
    let mut out = Vec::new();
    file.read_to_end(&mut out).map_err(error)?;
    Ok(out)
}

/// Preserve the failure verdict while recovering a still-identifiable active image.
fn recover_after_failure(
    checkout: &Checkout,
    active: Option<&Active<'_>>,
    reaped: bool,
    err: &str,
) -> String {
    let recoverable = [
        "superseded:",
        "incomplete: RTI interrupted",
        "incomplete: filesystem watcher boundary",
    ]
    .iter()
    .any(|prefix| err.starts_with(prefix));
    let recovery = match (active, reaped, recoverable) {
        (Some(current), true, true) => match current.restore_active(checkout) {
            Ok(()) => String::from("; restored active mutant"),
            Err(cleanup) => format!("; recovery failed: {cleanup}"),
        },
        _ => String::new(),
    };
    let record = checkout
        .root()
        .join("target/verus-mutants/in-place-original.json");
    format!(
        "{err}{recovery}; inspect {} if present before continuing",
        record.display()
    )
}

/// Outcome of a supervised command with a bounded timeout budget.
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the checkout facade"
)]
pub(crate) enum TimedOutput {
    /// Command exited before its timeout elapsed.
    Exited(Output),
    /// Timeout elapsed; contains any partial output captured before reaping.
    TimedOut(Output),
}

/// Idle and hard wall-clock timeout budget for a supervised command.
#[derive(Clone, Copy, Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the checkout facade"
)]
pub(crate) struct TimeoutBudget {
    /// Maximum total wall-clock duration regardless of output progress.
    pub hard: Duration,
    /// Maximum idle duration without new stdout output before timing out.
    pub idle: Duration,
}

/// Run a command while supervising its declared in-place mutations without a timeout.
pub(super) fn run(
    checkout: &Checkout,
    command: &mut Command,
    edits: &[Edit],
) -> Result<Output, String> {
    match run_inner(checkout, command, edits, None)? {
        TimedOutput::Exited(output) => Ok(output),
        TimedOutput::TimedOut(_) => Err("unexpected timeout without deadline".to_owned()),
    }
}

/// Run a non-mutating command under checkout supervision with an idle and hard timeout budget.
pub(super) fn run_with_timeout(
    checkout: &Checkout,
    command: &mut Command,
    budget: TimeoutBudget,
) -> Result<TimedOutput, String> {
    run_inner(checkout, command, &[], Some(budget))
}

/// Run a non-mutating command in its own process group with interrupt polling and idle/hard timeouts.
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the checkout facade"
)]
pub(crate) fn run_bounded(
    command: &mut Command,
    budget: TimeoutBudget,
) -> Result<TimedOutput, String> {
    command.env_remove("RTI_PARENT_EVIDENCE");
    let stdout = tempfile::tempfile().map_err(error)?;
    let error_file = tempfile::tempfile().map_err(error)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout.try_clone().map_err(error)?))
        .stderr(Stdio::from(error_file.try_clone().map_err(error)?));
    let mut child = command.process_group(0).spawn().map_err(error)?;
    let now = Instant::now();
    let hard_deadline = now.checked_add(budget.hard);
    let mut idle_deadline = now.checked_add(budget.idle);
    let mut last_bytes: u64 = 0;
    let outcome = loop {
        if let Err(err) = interruption() {
            break Err(err);
        }
        if exited(&child)? {
            break Ok(SuperviseOutcome::Exited);
        }
        if let Ok(meta) = stdout.metadata()
            && meta.len() > last_bytes
        {
            last_bytes = meta.len();
            idle_deadline = Instant::now().checked_add(budget.idle);
        }
        let current = Instant::now();
        if hard_deadline.is_some_and(|limit| current >= limit)
            || idle_deadline.is_some_and(|limit| current >= limit)
        {
            break Ok(SuperviseOutcome::TimedOut);
        }
        thread::sleep(Duration::from_millis(5));
    };
    if !matches!(outcome, Ok(SuperviseOutcome::Exited)) {
        stop(&child);
    }
    let status = reap(&mut child)?;
    match outcome {
        Err(err) => Err(err),
        Ok(SuperviseOutcome::TimedOut) => Ok(TimedOutput::TimedOut(Output {
            status,
            stdout: bytes(stdout)?,
            stderr: bytes(error_file)?,
        })),
        Ok(SuperviseOutcome::Exited) => Ok(TimedOutput::Exited(Output {
            status,
            stdout: bytes(stdout)?,
            stderr: bytes(error_file)?,
        })),
    }
}

/// Supervise a spawned command with optional declared edits and optional timeout budget.
#[expect(
    clippy::too_many_lines,
    reason = "process setup, supervision, reaping, and lifecycle verification form one atomic boundary"
)]
fn run_inner(
    checkout: &Checkout,
    command: &mut Command,
    edits: &[Edit],
    budget: Option<TimeoutBudget>,
) -> Result<TimedOutput, String> {
    command.env_remove("RTI_PARENT_EVIDENCE");
    checkout.watch.boundary(None)?;
    let journal = command
        .get_envs()
        .find(|(name, _)| *name == "RTI_RUN_DIR")
        .and_then(|(_, value)| value)
        .map(PathBuf::from)
        .map(|dir| crate::Journal::open(&dir, checkout.tree().as_inner()))
        .transpose()
        .map_err(error)?;
    let mut pending = BTreeMap::new();
    for edit in edits {
        if checkout.paths.optional(edit.path.as_path())
            || pending.insert(edit.id.as_inner().as_str(), edit).is_some()
        {
            return Err(format!("invalid or duplicate mutation {}", edit.id));
        }
    }
    let dir = tempfile::Builder::new()
        .prefix("rti-")
        .tempdir_in("/tmp")
        .map_err(error)?;
    let socket = dir.path().join("hook");
    let listener = UnixListener::bind(&socket).map_err(error)?;
    listener.set_nonblocking(true).map_err(error)?;
    let stdout = tempfile::tempfile().map_err(error)?;
    let error_file = tempfile::tempfile().map_err(error)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout.try_clone().map_err(error)?))
        .stderr(Stdio::from(error_file.try_clone().map_err(error)?));
    if !edits.is_empty() {
        command
            .env(
                "VERUS_MUTANTS_LIFECYCLE",
                env::current_exe().map_err(error)?,
            )
            .env(LIFECYCLE_SOCKET, &socket);
    }
    let mut child = command.process_group(0).spawn().map_err(error)?;
    let mut campaign = Campaign {
        checkout,
        pending,
        active: None,
        journal,
    };
    let completed = campaign.supervise(&listener, &child, budget, Some(&stdout));
    drop(listener);
    if !matches!(completed, Ok(SuperviseOutcome::Exited)) {
        stop(&child);
    }
    let reaped = reap(&mut child);
    match completed {
        Err(err) => {
            let diagnostic = match &reaped {
                Ok(_) => err,
                Err(cleanup) => format!("{err}; process cleanup failed: {cleanup}"),
            };
            let failure = recover_after_failure(
                checkout,
                campaign.active.as_ref(),
                reaped.is_ok(),
                &diagnostic,
            );
            return checkout.watch.remember(Err(failure));
        }
        Ok(SuperviseOutcome::TimedOut) => {
            let status = checkout.watch.remember(reaped)?;
            let stderr = checkout.watch.remember(bytes(error_file))?;
            let output = bytes(stdout);
            checkout.watch.boundary(None)?;
            return Ok(TimedOutput::TimedOut(Output {
                status,
                stdout: checkout.watch.remember(output)?,
                stderr,
            }));
        }
        Ok(SuperviseOutcome::Exited) => {}
    }
    let status = checkout.watch.remember(reaped)?;
    let stderr = checkout.watch.remember(bytes(error_file))?;
    if campaign.active.is_some() || !campaign.pending.is_empty() {
        if let Some(active) = &campaign.active {
            // The runner can exit before the source watcher delivers its last write.
            checkout.watch.remember(active.confirm(
                checkout,
                SourceImage::EitherKnown,
                "at runner exit",
            ))?;
            return checkout.watch.remember(Err(format!(
                "incomplete mutation lifecycle for active mutant {} ({} pending), runner exited {status}: {}",
                active.edit.id,
                campaign.pending.len(),
                String::from_utf8_lossy(&stderr)
            )));
        }
        return checkout.watch.remember(Err(format!(
            "incomplete mutation lifecycle between edits ({} pending), runner exited {status}: {}",
            campaign.pending.len(),
            String::from_utf8_lossy(&stderr)
        )));
    }
    let output = bytes(stdout);
    checkout.watch.boundary(None)?;
    Ok(TimedOutput::Exited(Output {
        status,
        stdout: checkout.watch.remember(output)?,
        stderr,
    }))
}

#[cfg(test)]
pub(super) mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "failed fixture operations invalidate their test"
    )]
    use super::{
        Command, Edit, LIFECYCLE_SOCKET, Ordering, Shutdown, UnixListener, UnixStream,
        arm_interrupts, env, fs, interruption, lifecycle_callback, prepared, run, thread,
    };
    use crate::checkout::test_support::{Fixture, checkout};
    use crate::mutation::MutantId;
    use crate::workspace::SourcePath;
    use crate::{EditSpan, SourceSubstitution, SourceSubstitutionError};
    use std::io::{Read as _, Write as _};
    use std::os::fd::OwnedFd;
    use std::path::Path;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use std::{io::ErrorKind, process, ptr, slice};

    /// Construct a valid fixture edit from primitive span and byte slices.
    fn fixture_edit(
        name: &str,
        path: &str,
        start: usize,
        end: usize,
        original: &[u8],
        replacement: &[u8],
    ) -> Edit {
        Edit {
            id: MutantId::try_new(name.to_owned()).expect("valid fixture mutant ID"),
            path: SourcePath::try_new(path.to_owned()).expect("valid fixture source path"),
            substitution: SourceSubstitution::try_new(
                EditSpan::try_new(start, end).expect("valid fixture span"),
                original.to_vec(),
                replacement.to_vec(),
            )
            .expect("valid fixture substitution"),
        }
    }

    /// Spawn this exact test in an isolated process to drive signal and mutation fixtures.
    pub(in crate::checkout) fn invoke(mode: &str) -> Command {
        let mut child = Command::new(env::current_exe().expect("test executable"));
        let test = if mode == "signal" {
            "checkout::campaign::tests::interruption::enforces_its_contract"
        } else {
            "checkout::campaign::tests::run::enforces_its_contract"
        };
        child
            .args(["--exact", test, "--nocapture"])
            .env("RTI_TEST_CHECKOUT_CASE", mode)
            .env_remove(LIFECYCLE_SOCKET);
        child
    }

    /// Drive real signal delivery without poisoning other tests in the libtest process.
    pub(super) fn signals(name: &str) {
        #[cfg(target_os = "macos")]
        use rustix::process::getpgrp;
        #[cfg(target_os = "macos")]
        assert!(
            !super::only_zombies(getpgrp().as_raw_pid().cast_unsigned())
                .expect("inspect live process group")
        );
        if env::var_os("RTI_TEST_CHECKOUT_CASE").is_some() {
            let first = arm_interrupts().expect("register handler");
            assert!(ptr::eq(first, arm_interrupts().expect("same handler")));
            interruption().expect("uninterrupted");
            assert!(
                Command::new("/bin/kill")
                    .args(["-TERM", &process::id().to_string()])
                    .status()
                    .expect("send signal")
                    .success()
            );
            let start = Instant::now();
            while !first.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(1) {
                thread::yield_now();
            }
            assert!(
                interruption()
                    .expect_err("cancellation must latch")
                    .contains("interrupted")
            );
        } else {
            let output = invoke("signal")
                .env("RTI_TEST_LABEL", name)
                .output()
                .expect("signal process");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
    }

    /// Require both the native invocation and the supervisor's acknowledgement.
    pub(super) fn callback(name: &str) {
        let dir = tempfile::tempdir().expect("socket directory");
        let file = dir.path().join("sock");
        let socket = Some(file.as_os_str().to_owned());
        let args = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>()
                .into_iter()
        };
        assert!(lifecycle_callback(None, args(&["prepare", name])).is_none());
        assert!(lifecycle_callback(socket.clone(), args(&["unknown", name])).is_none());
        assert!(lifecycle_callback(socket.clone(), args(&[])).is_none());
        assert!(matches!(
            lifecycle_callback(socket.clone(), args(&["applied"]))
                .expect("recognized phase")
                .expect_err("missing mutant id"),
            super::CheckoutError::LifecycleMissingMutantId
        ));
        assert!(matches!(
            lifecycle_callback(socket.clone(), args(&["restoring", name, "extra"]))
                .expect("recognized phase")
                .expect_err("unexpected arguments"),
            super::CheckoutError::LifecycleUnexpectedArgs
        ));
        let listener = UnixListener::bind(&file).expect("fixture socket");
        listener
            .set_nonblocking(true)
            .expect("bounded fixture responder");
        let oversized = "#".repeat(0x0001_0001);
        for reply in ["ok", "rejected", oversized.as_str()] {
            thread::scope(|scope| {
                let client =
                    scope.spawn(|| lifecycle_callback(socket.clone(), args(&["restoring", name])));
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            assert!(!client.is_finished(), "callback exited without a request");
                            thread::sleep(Duration::from_millis(5));
                        }
                        other => break other.expect("accept lifecycle request"),
                    }
                };
                stream
                    .set_nonblocking(false)
                    .expect("blocking fixture request");
                let mut contents = String::new();
                stream.read_to_string(&mut contents).expect("request body");
                let request: [String; 2] = serde_json::from_str(&contents).expect("phase and ID");
                assert_eq!(request, ["restoring", name]);
                // The receiver can close as soon as it has the entire permitted prefix.
                if let Err(err) = stream.write_all(reply.as_bytes()) {
                    assert_eq!(reply, oversized.as_str(), "ordinary response write: {err}");
                }
                drop(stream);
                let result = client
                    .join()
                    .expect("callback thread")
                    .expect("lifecycle recognized");
                if reply == "ok" {
                    result.expect("acknowledged");
                } else {
                    let retained = reply.get(..0x0001_0000).unwrap_or(reply);
                    let err = result.expect_err("rejected");
                    assert_eq!(
                        err.to_string(),
                        format!("lifecycle supervisor did not acknowledge: {retained}")
                    );
                    assert!(matches!(
                        err,
                        super::CheckoutError::LifecycleNotAcknowledged { response }
                            if response == retained
                    ));
                }
            });
        }
    }

    /// A test runner announces source writes through the same socket as the fork.
    fn phase(transition: &str, id: &str) {
        let mut stream =
            UnixStream::connect(env::var_os(LIFECYCLE_SOCKET).expect("supervisor socket"))
                .expect("connected");
        // One acknowledgement can include a five-second watcher fence and Git I/O.
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("bounded fixture acknowledgement");
        serde_json::to_writer(&stream, &[transition, id]).expect("request");
        stream.shutdown(Shutdown::Write).expect("complete request");
        let mut reply = String::new();
        stream.read_to_string(&mut reply).expect("acknowledgement");
        assert_eq!(reply, "ok");
    }

    /// Act as a cooperating runner or inject a protocol violation at the chosen boundary.
    #[expect(
        clippy::zombie_processes,
        reason = "the normal-exit fixture intentionally leaves a descendant for its supervisor to reap"
    )]
    fn runner(mode: &str) {
        fs::create_dir_all("target/verus-mutants").expect("runner state");
        let lock = fs::File::create("target/verus-mutants/in-place.lock").expect("runner lock");
        lock.try_lock().expect("own runner state");
        let id = env::var("RTI_TEST_MUTANT").expect("ID");
        if mode == "foreign-child" || mode == "normal-child" {
            let peer =
                UnixStream::connect(env::var_os("RTI_TEST_DESCENDANT").expect("probe socket"))
                    .expect("connect descendant probe");
            let mut descendant = Command::new("/bin/cat")
                .stdin(Stdio::from(OwnedFd::from(
                    peer.try_clone().expect("duplicate probe"),
                )))
                .stdout(Stdio::from(OwnedFd::from(peer)))
                .spawn()
                .expect("descendant");
            if mode == "foreign-child" {
                let (shutdown, received) = mpsc::channel();
                ctrlc::set_handler(move || {
                    let _sent = shutdown.send(());
                })
                .expect("install child shutdown handler");
                fs::write("other", b"external write").expect("foreign child write");
                received
                    .recv_timeout(Duration::from_secs(30))
                    .expect("supervisor requested shutdown");
                // A runner may need time to relay shutdown to its own oracle groups.
                thread::sleep(Duration::from_millis(300));
                fs::write("target/term-received", b"shutdown").expect("record SIGTERM");
                let _status = descendant.wait().expect("wait for fixture descendant");
            }
            return;
        }
        if mode == "missing" {
            return;
        }
        if mode == "before-prepare" {
            phase("applied", &id);
            return;
        }
        if mode == "wrong-id" {
            phase("prepare", "unlisted");
            return;
        }
        phase("prepare", &id);
        if mode == "duplicate" {
            phase("prepare", &id);
            return;
        }
        if mode == "replace-inode" {
            fs::write("target/replace", b"mutated").expect("create replacement");
            fs::rename("target/replace", "input").expect("replace input");
        } else if mode == "omit-write" {
            // Intentionally skip the expected source write.
        } else {
            fs::write("input", b"mutated").expect("apply");
        }
        phase("applied", &id);
        if mode == "exit-active" {
            return;
        }
        if mode == "foreign" {
            fs::write("other", b"edit").expect("foreign write");
            // Leave the complete mutant applied until the supervisor cancels this fixture.
            thread::sleep(Duration::from_secs(15));
            return;
        }
        if mode == "conflicting-edit" {
            fs::OpenOptions::new()
                .write(true)
                .open("input")
                .expect("open conflicting source")
                .write_all(b"new source")
                .expect("conflicting source write");
        }
        if mode == "wrong-order" {
            phase("restored", &id);
            return;
        }
        phase("restoring", &id);
        if mode != "omit-restore" {
            fs::write("input", b"original").expect("restore");
        }
        phase("restored", &id);
    }

    /// Exercise the operating-system boundaries that the public campaign supervises.
    fn supervise_child(name: &str) {
        use rustix::io::retry_on_intr;
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        use std::os::unix::process::CommandExt as _;
        recovery_descriptor(name);
        let fixture = Fixture::create();
        let checkout = checkout(&fixture);
        let mut campaign = super::Campaign {
            checkout: &checkout,
            pending: super::BTreeMap::new(),
            active: None,
            journal: None,
        };
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("child waits on its open input");
        assert!(!super::exited(&child).expect("live child"));
        assert_eq!(super::only_zombies(child.id()), Ok(false));
        drop(child.stdin.take());
        let pid = Pid::from_child(&child);
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        retry_on_intr(|| waitid(WaitId::Pid(pid), options)).expect("child exited");
        assert!(super::exited(&child).expect("exited child"));
        assert_eq!(super::only_zombies(child.id()), Ok(true));

        let ordinary_file = fs::File::open(checkout.root().join("Cargo.toml")).expect("manifest");
        let invalid = UnixListener::from(OwnedFd::from(ordinary_file));
        let expected = invalid.accept().expect_err("file is not a socket");
        let error = campaign.supervise(&invalid, &child, None, None);
        let folder = tempfile::tempdir_in("/tmp").expect("short socket directory");
        let listener = UnixListener::bind(folder.path().join(name)).expect("socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        campaign
            .supervise(&listener, &child, None, None)
            .expect("finished campaign");
        // Independent OS observation after the supervisor has noticed completion.
        let reserved = waitid(WaitId::Pid(pid), options);
        let status = child.wait().expect("reap the reserved group leader");
        assert_eq!(
            error.expect_err("unexpected accept failure"),
            expected.to_string()
        );
        assert!(reserved.expect("the leader was still waitable").is_some());
        assert!(status.success());
        request_progress(&mut campaign, &listener, name);
    }

    /// A pending callback can supply later fragments, fail at read, or be canceled by a source write.
    fn request_progress(campaign: &mut super::Campaign<'_>, listener: &UnixListener, name: &str) {
        let (connection, mut peer) = UnixStream::pair().expect("fragmented request");
        thread::scope(|scope| {
            let writer = scope.spawn(|| {
                peer.write_all(br#"["prepare","#).expect("first fragment");
                thread::sleep(Duration::from_millis(250));
                serde_json::to_writer(&peer, &name).expect("identifier");
                peer.write_all(b"]").expect("last fragment");
                peer.shutdown(Shutdown::Write).expect("request complete");
            });
            let refused = campaign.serve(connection).expect_err("unlisted mutation");
            assert!(
                refused.contains(&format!("unexpected or repeated mutant ID {name}")),
                "{refused}"
            );
            writer.join().expect("fragment writer");
        });
        // The listening socket is a real file descriptor whose read fails independently of readiness.
        let file = listener.try_clone().expect("listener copy");
        let mut invalid = UnixStream::from(OwnedFd::from(file));
        let read_error = invalid
            .read(&mut [0])
            .expect_err("listening socket is not connected");
        assert_eq!(
            campaign.serve(invalid).expect_err("permanent read failure"),
            format!("reading lifecycle callback: {read_error}")
        );
        let foreign = campaign.checkout.root().join("unapproved-write");
        thread::scope(|scope| {
            let writer = scope.spawn(|| {
                thread::sleep(Duration::from_millis(250));
                fs::write(&foreign, b"edit").expect("unapproved write");
            });
            let (waiting, _silent_peer) = UnixStream::pair().expect("pending request");
            assert!(
                campaign
                    .serve(waiting)
                    .expect_err("unexpected write during request")
                    .contains("unapproved-write")
            );
            writer.join().expect("source writer");
        });
    }

    /// Children and their descendants must stop together on completion or refusal.
    fn descendants(name: &str) {
        for scenario in ["foreign-child", "normal-child"] {
            let fixture = Fixture::create();
            let snapshot = checkout(&fixture);
            let socket_dir = tempfile::tempdir_in("/tmp").expect("short socket directory");
            let socket = socket_dir.path().join("descendant");
            let probe = UnixListener::bind(&socket).expect("descendant probe");
            probe.set_nonblocking(true).expect("queued connection only");
            let mut child = invoke(scenario);
            child
                .current_dir(&fixture.paths.root)
                .env("RTI_TEST_DESCENDANT", socket)
                .env("RTI_TEST_MUTANT", name);
            let edit = fixture_edit(name, "input", 0, 1, &[0], &[1]);
            let edits = if scenario == "foreign-child" {
                slice::from_ref(&edit)
            } else {
                &[]
            };
            let result = run(&snapshot, &mut child, edits);
            if scenario == "foreign-child" {
                assert!(result.expect_err("unexpected write").contains("superseded"));
                assert_eq!(
                    fs::read(fixture.paths.root.join("target/term-received"))
                        .expect("child handled SIGTERM"),
                    b"shutdown"
                );
            } else {
                assert!(result.expect("successful child").status.success());
            }
            let (mut connection, _) = probe.accept().expect("descendant connected before exit");
            connection.set_nonblocking(true).expect("nonblocking probe");
            if let Err(err) = connection.write_all(b"still alive") {
                assert!(matches!(
                    err.kind(),
                    ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                ));
            }
            let _closed = connection.shutdown(Shutdown::Write);
            let started = Instant::now();
            let response = loop {
                match connection.read(&mut [0]) {
                    Err(err)
                        if err.kind() == ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(30) =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    outcome => break outcome,
                }
            };
            match response {
                Ok(bytes) => assert_eq!(bytes, 0, "descendant escaped {scenario} cleanup"),
                Err(err) => assert_eq!(err.kind(), ErrorKind::ConnectionReset),
            }
        }
    }

    /// Observe the four confirmed phases and the source file each named.
    fn recorded(journal_dir: &Path, name: &str) {
        let lines = fs::read_to_string(journal_dir.join("events.jsonl")).expect("journal");
        let phases: Vec<_> = lines
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("event"))
            .filter(|row| row.get("mutant").and_then(serde_json::Value::as_str) == Some(name))
            .map(|row| {
                (
                    row.get("kind").cloned(),
                    row.pointer("/details/path").cloned(),
                )
            })
            .collect();
        assert_eq!(
            phases,
            super::PHASES.map(|phase| (Some(phase.into()), Some("input".into())))
        );
    }

    /// Inspect the working files after a superseded test campaign.
    fn confirm_recovery(fixture: &Fixture, scenario: &str, err: &str) {
        if scenario == "conflicting-edit" {
            assert_eq!(
                fs::read(fixture.paths.root.join("input")).expect("new source"),
                b"new source"
            );
        }
        if scenario == "foreign" {
            assert!(err.contains("restored active mutant"), "{err}");
            assert_eq!(
                fs::read(fixture.paths.root.join("input")).expect("restored source"),
                b"original"
            );
            assert_eq!(
                fs::read(fixture.paths.root.join("other")).expect("external source"),
                b"edit"
            );
        }
    }

    /// Both parts of the recovery witness are required on the opened file.
    fn recovery_descriptor(name: &str) {
        use crate::checkout::CheckoutFailure;
        let fixture = Fixture::create();
        fixture.write("input", b"original");
        fixture.write("replacement", name.as_bytes());
        let checkout = checkout(&fixture);
        let edit = fixture_edit(name, "input", 0, 8, b"original", name.as_bytes());
        let mut active = prepared(&checkout, &edit).expect("prepare recovery witness");
        let input = fixture.paths.root.join("input");
        let replacement = fixture.paths.root.join("replacement");
        let check = |path: &Path| {
            let mut file = fs::File::open(path).expect("open recovery candidate");
            active.check_recovery_file(&mut file, path)
        };
        assert!(check(&input).expect("already restored descriptor"));
        active
            .confirm(&checkout, super::SourceImage::EitherKnown, "at runner exit")
            .expect("known original at runner exit");
        fixture.write("input", b"foreign bytes");
        assert!(
            check(&input)
                .expect_err("changed bytes")
                .contains("source changed")
        );
        assert!(
            check(&replacement)
                .expect_err("changed inode")
                .contains("source changed")
        );
        fixture.write("input", name.as_bytes());
        assert!(!check(&input).expect("matching mutant descriptor"));
        active
            .confirm(&checkout, super::SourceImage::EitherKnown, "at runner exit")
            .expect("known mutant at runner exit");
        check_recovery_phases(&fixture, &checkout, &mut active, &input, name);
        recovery_record(&checkout, &active);
        let unchanged = active
            .confirm(&checkout, super::SourceImage::Mutated, "applied")
            .expect_err("the runner did not replace the original");
        assert!(unchanged.starts_with("incomplete:"));
        fixture.write("input", b"a competing save");
        let changed = active
            .confirm(&checkout, super::SourceImage::EitherKnown, "at runner exit")
            .expect_err("external bytes displace both known source images");
        assert!(changed.starts_with("superseded:"));
        assert!(matches!(
            checkout.watch.failure(changed),
            CheckoutFailure::Superseded(_)
        ));
        fs::remove_file(&input).expect("remove captured source");
        let missing = active
            .confirm(&checkout, super::SourceImage::Original, "restored")
            .expect_err("captured source disappeared");
        assert!(missing.starts_with("superseded: source path input disappeared"));
        assert!(matches!(
            checkout.finish_attested(),
            Err(CheckoutFailure::Superseded(_))
        ));
        confirm_path_changes(name);
    }

    /// Verify un-reaped vs reaped recovery behavior across all active mutation phases.
    fn check_recovery_phases(
        fixture: &Fixture,
        checkout: &super::Checkout,
        active: &mut super::Active<'_>,
        input: &Path,
        name: &str,
    ) {
        let timeout = "incomplete: filesystem watcher boundary: timed out waiting on channel";
        let incomplete = super::recover_after_failure(checkout, Some(active), false, timeout);
        assert!(incomplete.starts_with(timeout) && !incomplete.contains("restored active mutant"));
        assert_eq!(fs::read(input).expect("mutation retained"), name.as_bytes());
        for phase in [
            super::Phase::Applying,
            super::Phase::Checking,
            super::Phase::Restoring,
        ] {
            active.phase = phase;
            fixture.write("input", name.as_bytes());
            let recovered = super::recover_after_failure(checkout, Some(active), true, timeout);
            assert!(recovered.starts_with(timeout) && recovered.contains("restored active mutant"));
            assert_eq!(fs::read(input).expect("source restored"), b"original");
        }
    }

    /// Distinguish inode replacement, non-directory parents, and symlink loops during confirmation.
    fn confirm_path_changes(name: &str) {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::create();
        fixture.write("nested/input", b"original");
        let checkout = checkout(&fixture);
        let edit = fixture_edit(name, "nested/input", 0, 8, b"original", name.as_bytes());
        let active = prepared(&checkout, &edit).expect("prepare nested witness");
        let replacement = fixture.paths.root.join("target/replacement");
        fs::write(&replacement, b"original").expect("same-byte replacement");
        fs::rename(&replacement, fixture.paths.root.join("nested/input"))
            .expect("replace nested inode");
        assert!(
            active
                .confirm(&checkout, super::SourceImage::Original, "restored")
                .expect_err("replaced inode with unchanged bytes")
                .contains("ceased to be a regular source file")
        );
        let parent = fixture.paths.root.join("nested");
        fs::remove_dir_all(&parent).expect("remove nested directory");
        fs::write(&parent, b"regular file").expect("replace parent with file");
        assert!(
            active
                .confirm(&checkout, super::SourceImage::Original, "restored")
                .expect_err("non-directory parent")
                .starts_with("superseded: source path nested/input changed")
        );
        fs::remove_file(&parent).expect("remove blocking file");
        symlink("nested", &parent).expect("self-referential parent link");
        assert!(
            active
                .confirm(&checkout, super::SourceImage::Original, "restored")
                .expect_err("symlink loop parent")
                .starts_with("superseded: source path nested/input changed")
        );
    }

    /// Keep an unowned recovery record and honor the runner's lock.
    fn recovery_record(checkout: &super::Checkout, active: &super::Active<'_>) {
        use rustix::fs::OFlags;
        use serde_json::json;
        let state = checkout.root().join("target/verus-mutants");
        let record = state.join("in-place-original.json");
        let initial_lock = fs::File::create(state.join("in-place.lock")).expect("runner lock file");
        let directory = super::Active::open_recovery_directory(checkout.root())
            .expect("open recovery state")
            .expect("recovery state exists");
        let opened_lock = super::Active::open_recovery_descriptor(
            &directory,
            "in-place.lock",
            OFlags::RDWR.union(OFlags::CREATE),
        )
        .expect("open lock descriptor");
        super::Active::confirm_recovery_descriptor(&directory, "in-place.lock", &opened_lock)
            .expect("unchanged lock descriptor");
        let lock_path = state.join("in-place.lock");
        let replacement_lock = state.join("in-place.lock.next");
        fs::write(&replacement_lock, b"").expect("replacement lock");
        fs::rename(&replacement_lock, &lock_path).expect("swap lock inode");
        assert!(
            super::Active::confirm_recovery_descriptor(&directory, "in-place.lock", &opened_lock)
                .expect_err("replaced recovery descriptor")
                .contains("changed")
        );
        drop((opened_lock, initial_lock));
        let lock = fs::File::create(&lock_path).expect("restored runner lock file");
        for (file, original) in [("other", "original"), ("input", "different")] {
            let foreign = json!({"file": file, "original": original}).to_string();
            fs::write(&record, &foreign).expect("foreign recovery record");
            assert!(
                active
                    .restore_active(checkout)
                    .expect_err("different recovery record")
                    .contains("does not match")
            );
            assert_eq!(
                fs::read_to_string(&record).expect("record preserved"),
                foreign
            );
        }
        for foreign in [
            r#"{"file":"input","original":"original","extra":1}"#,
            r#"["input","original"]"#,
        ] {
            fs::write(&record, foreign).expect("write foreign recovery record");
            assert!(active.restore_active(checkout).is_err());
            assert_eq!(
                fs::read_to_string(&record).expect("foreign record preserved"),
                foreign
            );
        }
        let matching = "{\n  \"original\": \"original\",\n  \"file\": \"input\"\n}\n";
        let limit = active
            .original
            .len()
            .checked_add(active.edit.path.as_inner().len())
            .and_then(|bytes| bytes.checked_mul(6))
            .and_then(|bytes| bytes.checked_add(128))
            .expect("record limit");
        let mut bounded = matching.to_owned();
        let padding = limit.checked_sub(bounded.len()).expect("padding fits");
        bounded.push_str(&" ".repeat(padding));
        assert_eq!(bounded.len(), limit);
        fs::write(&record, &bounded).expect("write max-sized recovery record");
        active
            .restore_active(checkout)
            .expect("clear max-sized matching record");
        assert!(!record.exists());
        bounded.push(' ');
        fs::write(&record, &bounded).expect("write oversized recovery record");
        assert!(
            active
                .restore_active(checkout)
                .expect_err("oversized recovery record")
                .contains("size bound")
        );
        assert_eq!(
            fs::read_to_string(&record).expect("oversized record preserved"),
            bounded
        );
        fs::write(&record, matching).expect("matching recovery record");
        let input = checkout.root().join(&active.edit.path);
        fs::write(&input, &active.mutated).expect("apply fixture mutation");
        lock.try_lock().expect("simulated runner still owns lock");
        assert!(active.restore_active(checkout).is_err());
        assert_eq!(
            fs::read(&input).expect("locked source preserved"),
            active.mutated
        );
        assert_eq!(
            fs::read_to_string(&record).expect("record still locked"),
            matching
        );
        drop(lock);
        active
            .restore_active(checkout)
            .expect("clear matching record");
        assert!(!record.exists());
    }

    /// Check every allowed state transition and representative rejected transitions.
    pub(super) fn protocol(name: &str) {
        if let Ok(mode) = env::var("RTI_TEST_CHECKOUT_CASE") {
            runner(&mode);
            return;
        }
        supervise_child(name);
        descendants(name);
        check_scenarios(name);
    }

    /// Verify smart-constructor rejections for invalid byte substitutions.
    fn check_substitution_rejections() {
        assert_eq!(
            SourceSubstitution::try_new(
                EditSpan::try_new(0, 9).expect("valid span"),
                b"original".to_vec(),
                b"mutated".to_vec(),
            ),
            Err(SourceSubstitutionError::WidthMismatch)
        );
        assert_eq!(
            SourceSubstitution::try_new(
                EditSpan::try_new(0, 8).expect("valid span"),
                b"original".to_vec(),
                b"original".to_vec(),
            ),
            Err(SourceSubstitutionError::Unchanged)
        );
    }

    /// Evaluate each runner outcome against a fresh checkout.
    fn check_scenarios(name: &str) {
        for (scenario, expected) in [
            ("valid", None),
            ("missing", Some("between edits (1 pending)")),
            ("before-prepare", Some("unexpected")),
            ("wrong-id", Some("unexpected")),
            ("duplicate", Some("out-of-order")),
            ("omit-write", Some("applied bytes differ")),
            ("exit-active", Some("for active mutant ")),
            ("replace-inode", Some("superseded")),
            ("foreign", Some("superseded")),
            ("conflicting-edit", Some("superseded")),
            ("wrong-order", Some("out-of-order")),
            ("omit-restore", Some("restored bytes differ")),
        ] {
            let fixture = Fixture::create();
            fixture.write("input", b"original");
            let snapshot = checkout(&fixture);
            let mut edit = fixture_edit(name, "input", 0, 8, b"original", b"mutated");
            let journal_dir = fixture.paths.root.join("target/campaign-journal");
            if scenario == "valid" {
                fs::create_dir_all(&journal_dir).expect("create run directory");
                crate::Journal::create(&journal_dir, snapshot.tree().as_inner()).expect("journal");
            }
            let run_one = |edits: &[Edit]| {
                let mut command = invoke(scenario);
                if scenario == "valid" {
                    command.env("RTI_RUN_DIR", &journal_dir);
                }
                command
                    .current_dir(&fixture.paths.root)
                    .env("RTI_TEST_MUTANT", name);
                run(&snapshot, &mut command, edits)
            };
            if scenario == "valid" {
                let output = run_one(slice::from_ref(&edit)).expect("complete lifecycle");
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
                assert_eq!(
                    fs::read(fixture.paths.root.join("input")).expect("restored bytes"),
                    b"original"
                );
                recorded(&journal_dir, name);
                let _err =
                    SourcePath::try_new("../input".to_owned()).expect_err("invalid relative path");
                edit.path = SourcePath::try_new("target/generated".to_owned())
                    .expect("syntactically valid output path");
                assert!(
                    run_one(slice::from_ref(&edit))
                        .expect_err("output path")
                        .contains("invalid")
                );
                let out_of_bounds = fixture_edit(name, "input", 0, 9, b"original!", b"mutated");
                assert!(
                    run_one(slice::from_ref(&out_of_bounds))
                        .expect_err("invalid original span")
                        .contains("span")
                );
                check_substitution_rejections();
                let duplicate = [
                    fixture_edit(name, "input", 0, 8, b"original", b"mutated"),
                    fixture_edit(name, "input", 0, 8, b"original", b"mutated"),
                ];
                assert!(
                    run_one(&duplicate)
                        .expect_err("duplicate identity")
                        .contains("invalid")
                );
            } else {
                let err = run_one(slice::from_ref(&edit)).expect_err("incomplete campaign");
                assert!(
                    err.contains(expected.expect("error expected")),
                    "{scenario}: {err}"
                );
                confirm_recovery(&fixture, scenario, &err);
                if scenario == "missing" {
                    let failure = snapshot
                        .finish_attested()
                        .expect_err("an incomplete campaign cannot attest the checkout");
                    assert!(failure.to_string().contains("between edits"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// Evidence for `arm_interrupts`.
    mod arm_interrupts {
        /// Exercise the fixed boundary values.
        #[test]
        fn enforces_its_contract() {
            super::super::test_support::signals("file with spaces");
        }
    }
    /// Evidence for `interruption`.
    mod interruption {
        /// Exercise the fixed boundary values.
        #[test]
        fn enforces_its_contract() {
            super::super::test_support::signals("file with spaces");
        }
    }
    /// Evidence for `lifecycle_callback`.
    mod lifecycle_callback {
        /// Exercise the fixed boundary values.
        #[test]
        fn enforces_its_contract() {
            super::super::test_support::callback("file with spaces");
        }
    }
    /// Evidence for `run`.
    mod run {
        /// Exercise the fixed boundary values.
        #[test]
        fn enforces_its_contract() {
            super::super::test_support::protocol("mutant-with-hyphens");
        }
    }
}

#[cfg(test)]
mod proptests {
    /// Evidence for `arm_interrupts`.
    mod arm_interrupts {
        use crate::checkout::test_support::cases;
        proptest::proptest! {
        #![proptest_config(cases(2))]
        #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::test_support::signals(&name); }
        }
    }
    /// Evidence for `interruption`.
    mod interruption {
        use crate::checkout::test_support::cases;
        proptest::proptest! {
        #![proptest_config(cases(2))]
        #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::test_support::signals(&name); }
        }
    }
    /// Evidence for `lifecycle_callback`.
    mod lifecycle_callback {
        use crate::checkout::test_support::cases;
        proptest::proptest! {
        #![proptest_config(cases(2))]
        #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::test_support::callback(&name); }
        }
    }
    /// Evidence for `run`.
    mod run {
        use crate::checkout::test_support::cases;
        proptest::proptest! {
        #![proptest_config(cases(2))]
        #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::test_support::protocol(&name); }
        }
    }
}
