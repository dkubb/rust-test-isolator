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
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(test)]
use super::CheckoutFailure;
use super::{Checkout, CheckoutError, Edit, RecoveryOutcome, git, watch::FileIdentity};
use crate::mutation::MutantId;

/// Install the process-local cancellation hook before starting the watcher.
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the checkout facade"
)]
pub(crate) fn arm_interrupts() -> Result<&'static AtomicBool, CheckoutError> {
    /// A signal latches process-wide cancellation for every observer.
    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    /// Register the OS handler exactly once.
    static HANDLER: OnceLock<Result<(), String>> = OnceLock::new();
    if let Err(err) = HANDLER.get_or_init(|| {
        ctrlc::set_handler(|| INTERRUPTED.store(true, Ordering::Release))
            .map_err(|cause| cause.to_string())
    }) {
        return Err(CheckoutError::InterruptHandler(err.clone()));
    }
    Ok(&INTERRUPTED)
}

/// Return an incomplete outcome when a terminal or supervisor cancels the run.
pub(super) fn interruption() -> Result<(), CheckoutError> {
    if arm_interrupts()?.load(Ordering::Acquire) {
        Err(CheckoutError::Interrupted)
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
/// Lifecycle callback phase exchanged with the pinned mutation runner.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum LifecyclePhase {
    /// Runner applied the mutation before checking it.
    #[verin(wire = "applied")]
    Applied,
    /// Runner requests permission to write the candidate mutation.
    #[verin(wire = "prepare")]
    Prepare,
    /// Runner finished restoring the saved source.
    #[verin(wire = "restored")]
    Restored,
    /// Runner requests permission to restore the checked source.
    #[verin(wire = "restoring")]
    Restoring,
}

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
    let phase = LifecyclePhase::parse(&args.next()?).ok()?;
    Some((|| {
        let id = args.next().ok_or(CheckoutError::LifecycleMissingMutantId)?;
        if args.next().is_some() {
            return Err(CheckoutError::LifecycleUnexpectedArgs);
        }
        let stream = UnixStream::connect(address)?;
        serde_json::to_writer(&stream, &(phase, id))?;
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

/// RAII guard for `in-place.lock` that explicitly unlocks the open file description on drop.
///
/// Simply closing a `File` leaves an `flock` lock held if a concurrent `fork()` briefly
/// duplicated the descriptor before `execve()`; calling `unlock()` releases the OFD lock
/// immediately regardless of inherited pre-exec descriptors.
#[derive(Debug)]
struct RecoveryLock(File);

impl Drop for RecoveryLock {
    fn drop(&mut self) {
        let _unlocked = self.0.unlock();
    }
}

/// Complete original and mutant bytes for the currently authorized edit.
struct Active<'source> {
    /// Mutation identity, path and expected replaced span.
    edit: &'source Edit,
    /// Device and inode of the source file before its first in-place write.
    identity: FileIdentity,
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
    fn restore_active(&self, checkout: &Checkout) -> Result<(), CheckoutError> {
        use std::io::SeekFrom;
        use std::os::unix::fs::OpenOptionsExt as _;
        let state = Self::open_recovery_directory(checkout.root())?;
        let _lock = state.as_ref().map(Self::lock_recovery).transpose()?;
        let path = checkout.root().join(&self.edit.path);
        if path.canonicalize()? != path {
            return Err(CheckoutError::RecoverySourcePathChanged);
        }
        let flags = OFlags::NOFOLLOW.union(OFlags::NONBLOCK);
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags.bits().cast_signed())
            .open(&path)?;
        if !self.check_recovery_file(&mut file, &path)? {
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&self.original)?;
            file.set_len(u64::try_from(self.original.len())?)?;
        }
        file.sync_all()?;
        self.confirm(checkout, SourceImage::Original, "after recovery")?;
        if let Some(directory) = state {
            self.clear_recovery_record(checkout, &directory)?;
        }
        Ok(())
    }

    /// Open the runner state relative to physical directory descriptors.
    fn open_recovery_directory(root: &Path) -> Result<Option<File>, CheckoutError> {
        use rustix::fs::{CWD, Mode, openat};
        let flags = OFlags::RDONLY
            .union(OFlags::DIRECTORY)
            .union(OFlags::NOFOLLOW)
            .union(OFlags::CLOEXEC);
        let checkout = openat(CWD, root, flags, Mode::empty())?;
        let target = match openat(checkout, "target", flags, Mode::empty()) {
            Ok(target) => target,
            Err(Errno::NOENT) => return Ok(None),
            Err(cause) => return Err(CheckoutError::Errno(cause)),
        };
        match openat(target, "verus-mutants", flags, Mode::empty()) {
            Ok(state) => Ok(Some(File::from(state))),
            Err(Errno::NOENT) => Ok(None),
            Err(cause) => Err(CheckoutError::Errno(cause)),
        }
    }

    /// Hold the runner lock across the entire recovery whenever its state exists.
    fn lock_recovery(state: &File) -> Result<RecoveryLock, CheckoutError> {
        let name = "in-place.lock";
        let lock = Self::open_recovery_descriptor(state, name, OFlags::RDWR.union(OFlags::CREATE))?;
        lock.try_lock()?;
        let guard = RecoveryLock(lock);
        Self::confirm_recovery_descriptor(state, name, &guard.0)?;
        Ok(guard)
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
    fn confirm_recovery_descriptor(
        state: &File,
        name: &str,
        file: &File,
    ) -> Result<(), CheckoutError> {
        use rustix::fs::{AtFlags, fstat, statat};
        let opened = fstat(file)?;
        let current = statat(state, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if opened.st_dev != current.st_dev || opened.st_ino != current.st_ino {
            return Err(CheckoutError::RecoveryEntryChanged {
                name: name.to_owned(),
            });
        }
        Ok(())
    }

    /// Clear only the pinned runner's record for the source we have restored.
    fn clear_recovery_record(
        &self,
        checkout: &Checkout,
        state: &File,
    ) -> Result<(), CheckoutError> {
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
            Err(cause) => return Err(CheckoutError::Errno(cause)),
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
            .ok_or(CheckoutError::RecoveryRecordLengthOverflow)?;
        let read_limit = limit
            .checked_add(1)
            .ok_or(CheckoutError::RecoveryRecordLengthOverflow)?;
        let mut bytes = Vec::new();
        (&backup).take(read_limit).read_to_end(&mut bytes)?;
        if u64::try_from(bytes.len())? > limit {
            return Err(CheckoutError::RecoveryRecordTooLarge);
        }
        // Serde also permits positional arrays for structs. The runner emits an object.
        if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err(CheckoutError::RecoveryRecordExpectedObject);
        }
        let document: Record = serde_json::from_slice(&bytes)?;
        if document.file != self.edit.path.as_path()
            || document.original.as_bytes() != self.original
        {
            return Err(CheckoutError::RecoveryRecordMismatch);
        }
        self.confirm(
            checkout,
            SourceImage::Original,
            "before clearing recovery record",
        )?;
        Self::confirm_recovery_descriptor(state, record, &backup)?;
        unlinkat(state, record, AtFlags::empty())?;
        Ok(())
    }

    /// Indicate whether a matching descriptor already contains the original image.
    fn check_recovery_file(&self, file: &mut File, path: &Path) -> Result<bool, CheckoutError> {
        let metadata = file.metadata()?;
        let extent = self.original.len().max(self.mutated.len());
        let limit = u64::try_from(extent)?;
        let changed = || CheckoutError::RecoverySourceChanged {
            path: path.to_path_buf(),
        };
        if !metadata.is_file()
            || FileIdentity::from_metadata(&metadata) != self.identity
            || metadata.len() > limit
        {
            return Err(changed());
        }
        let mut bytes = Vec::new();
        let read_limit = limit
            .checked_add(1)
            .ok_or(CheckoutError::RecoverySourceLengthOverflow)?;
        file.take(read_limit).read_to_end(&mut bytes)?;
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
    ) -> Result<fs::Metadata, CheckoutError> {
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
                CheckoutError::Io(cause)
            }
        };
        let metadata = fs::symlink_metadata(&file).map_err(read_error)?;
        let identity = FileIdentity::from_metadata(&metadata);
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
            return Err(CheckoutError::IncompleteSourceBytes { detail });
        }
        Ok(metadata)
    }
}

/// Check the listed span against the captured source before authorizing mutation.
fn prepared<'source>(
    checkout: &Checkout,
    edit: &'source Edit,
) -> Result<Active<'source>, CheckoutError> {
    let original = git::blob(checkout.root(), checkout.tree(), edit.path.as_path())?
        .ok_or(CheckoutError::MissingCapturedMutationSource)?;
    let range = edit.substitution.span().range();
    if original.get(range.clone()) != Some(edit.substitution.original().as_bytes()) {
        return Err(CheckoutError::InvalidEditSpanOrBytes {
            id: edit.id.clone(),
        });
    }
    let mut mutated = original.clone();
    mutated.splice(
        range,
        edit.substitution.replacement().as_bytes().iter().copied(),
    );
    let metadata = fs::symlink_metadata(checkout.root().join(&edit.path))?;
    let active = Active {
        edit,
        identity: FileIdentity::from_metadata(&metadata),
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
    pending: BTreeMap<&'source MutantId, &'source Edit>,
    /// Single mutation authorized to occupy the live checkout.
    active: Option<Active<'source>>,
    /// Optional journal shared with the native execution results.
    journal: Option<crate::Journal>,
}

/// Outcome of supervising a non-mutating child process against an idle and hard deadline.
#[derive(Debug)]
enum SuperviseOutcome {
    /// Child process exited before any deadline elapsed.
    Exited,
    /// Execution deadline elapsed before the child exited.
    TimedOut,
}

impl Campaign<'_> {
    /// Validate one transition before acknowledging it to the runner.
    fn observe(&mut self, phase: LifecyclePhase, id: &MutantId) -> Result<(), CheckoutError> {
        self.checkout
            .watch
            .boundary(self.active.as_ref().map(Active::access))?;
        let file = match phase {
            LifecyclePhase::Prepare if self.active.is_none() => {
                let edit = self
                    .pending
                    .remove(id)
                    .ok_or_else(|| CheckoutError::UnexpectedMutantId { id: id.clone() })?;
                self.active = Some(prepared(self.checkout, edit)?);
                edit.path.as_path()
            }
            LifecyclePhase::Applied
            | LifecyclePhase::Prepare
            | LifecyclePhase::Restored
            | LifecyclePhase::Restoring => {
                let active = self
                    .active
                    .as_mut()
                    .filter(|active| &active.edit.id == id)
                    .ok_or_else(|| CheckoutError::UnexpectedLifecyclePhase {
                        id: id.clone(),
                        phase,
                    })?;
                let file = active.edit.path.as_path();
                let milestone = match phase {
                    LifecyclePhase::Applied => Milestone::Applied,
                    LifecyclePhase::Restoring => Milestone::Restoring,
                    LifecyclePhase::Restored => Milestone::Restored,
                    LifecyclePhase::Prepare => {
                        return Err(CheckoutError::OutOfOrderLifecycle {
                            id: id.clone(),
                            phase,
                        });
                    }
                };
                let (expected, next) = active.phase.advance(milestone).ok_or_else(|| {
                    CheckoutError::OutOfOrderLifecycle {
                        id: id.clone(),
                        phase,
                    }
                })?;
                let verified = active.confirm(self.checkout, expected, phase.as_str())?;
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
            let details = serde_json::json!({"path": file});
            let event = match phase {
                LifecyclePhase::Restored => crate::JournalEvent::Restored {
                    details,
                    mutant: id.clone(),
                },
                LifecyclePhase::Applied | LifecyclePhase::Prepare | LifecyclePhase::Restoring => {
                    crate::JournalEvent::activity(phase.as_str(), Some(id), details)?
                }
            };
            log.record(&event)?;
        }
        Ok(())
    }

    /// Receive one synchronous callback from the private Unix socket.
    fn serve(&mut self, mut stream: UnixStream) -> Result<(), CheckoutError> {
        // BSD accepted sockets inherit the listener's nonblocking status. A
        // callback may connect before its request bytes reach the socket.
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_millis(100)))?;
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
                .ok_or(CheckoutError::LifecycleDeadlineElapsed)?;
            match input.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => message.extend(chunk.iter().take(count)),
                Err(source) => {
                    if !matches!(
                        source.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) {
                        return Err(CheckoutError::LifecycleCallbackRead { source });
                    }
                }
            }
        }
        let (raw_phase, id): (String, MutantId) = match serde_json::from_slice(&message) {
            Ok(parsed) => parsed,
            Err(source) => {
                let err = CheckoutError::from(source);
                let _sent = stream.write_all(crate::format_error_chain(&err).as_bytes());
                return Err(err);
            }
        };
        let outcome = match LifecyclePhase::parse(&raw_phase) {
            Ok(phase) => self.observe(phase, &id),
            Err(_err) => self
                .checkout
                .watch
                .boundary(self.active.as_ref().map(Active::access))
                .and_then(|()| {
                    if self
                        .active
                        .as_ref()
                        .is_some_and(|active| active.edit.id == id)
                    {
                        Err(CheckoutError::OutOfOrderUnknownLifecyclePhase {
                            id,
                            phase: raw_phase,
                        })
                    } else {
                        Err(CheckoutError::UnknownLifecyclePhase {
                            id,
                            phase: raw_phase,
                        })
                    }
                }),
        };
        match outcome {
            Ok(()) => Ok(stream.write_all(b"ok")?),
            Err(err) => {
                let _sent = stream.write_all(crate::format_error_chain(&err).as_bytes());
                Err(err)
            }
        }
    }

    /// Continuously process filesystem events and source lifecycle callbacks using an injectable
    /// exit-poll predicate.
    fn supervise_with_poll(
        &mut self,
        listener: &UnixListener,
        child: &Child,
        mut poll: impl FnMut(&Child) -> Result<bool, CheckoutError>,
    ) -> SupervisionOutcome<()> {
        loop {
            if let Err(err) = self
                .checkout
                .watch
                .check(self.active.as_ref().map(Active::access))
            {
                return SupervisionOutcome::NeedsStop(Err(err));
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    if let Err(err) = self.serve(stream) {
                        return SupervisionOutcome::NeedsStop(Err(err));
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => (),
                Err(err) => return SupervisionOutcome::NeedsStop(Err(CheckoutError::Io(err))),
            }
            match poll(child) {
                Ok(true) => return SupervisionOutcome::Exited(()),
                Ok(false) => {}
                Err(err) if is_echild_error(&err) => {
                    return SupervisionOutcome::LostOwnership(err);
                }
                Err(err) => return SupervisionOutcome::NeedsStop(Err(err)),
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Continuously process filesystem events and source lifecycle callbacks.
    fn supervise(&mut self, listener: &UnixListener, child: &Child) -> SupervisionOutcome<()> {
        self.supervise_with_poll(listener, child, exited)
    }
}

/// Observe exit without releasing the PID that identifies the runner's group.
fn exited(child: &Child) -> Result<bool, CheckoutError> {
    use rustix::io::retry_on_intr;
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let options = WaitIdOptions::EXITED
        .union(WaitIdOptions::NOHANG)
        .union(WaitIdOptions::NOWAIT);
    Ok(retry_on_intr(|| waitid(WaitId::Pid(Pid::from_child(child)), options))?.is_some())
}

/// Return whether `err` represents `ECHILD`, meaning this process no longer owns the child PID.
fn is_echild_error(err: &CheckoutError) -> bool {
    matches!(err, CheckoutError::Errno(errno) if *errno == Errno::CHILD)
        || matches!(
            err,
            CheckoutError::Io(io_err)
                if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
        )
}

/// Result of attempting a graceful `SIGTERM` stop on a supervised process group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StopOutcome {
    /// This process still owns the leader PID (or observed exit) and may safely escalate and reap.
    Owned,
    /// Polling returned `ECHILD`, meaning the leader PID is no longer owned and must not be signaled again.
    LostOwnership,
}

/// Give the fork or parallel coordinator time to forward SIGTERM to its workers and clean scratch
/// before escalating to SIGKILL (`verus-mutants` 10s < coordinator 11s < outer checkout 16s),
/// using an injectable exit-poll predicate.
///
/// Non-`ECHILD` polling errors still send `SIGTERM` and preserve the grace window so an owned
/// leader can forward cancellation to independently grouped descendants, and ownership is
/// re-checked once more at grace expiration before escalating to `SIGKILL`.
fn stop_with_poll(
    child: &Child,
    grace: Duration,
    mut poll: impl FnMut(&Child) -> Result<bool, CheckoutError>,
) -> StopOutcome {
    match poll(child) {
        Ok(true) => return StopOutcome::Owned,
        Err(err) if is_echild_error(&err) => return StopOutcome::LostOwnership,
        Ok(false) | Err(_) => {}
    }
    let _graceful = signal(child, Signal::TERM);
    let started = Instant::now();
    while grace.checked_sub(started.elapsed()).is_some() {
        match poll(child) {
            Ok(true) => return StopOutcome::Owned,
            Err(err) if is_echild_error(&err) => return StopOutcome::LostOwnership,
            Ok(false) | Err(_) => {}
        }
        thread::sleep(Duration::from_millis(25));
    }
    match poll(child) {
        Err(err) if is_echild_error(&err) => StopOutcome::LostOwnership,
        Ok(_) | Err(_) => StopOutcome::Owned,
    }
}

/// Give the fork or parallel coordinator time to forward SIGTERM to its workers and clean scratch
/// before escalating to SIGKILL (`verus-mutants` 10s < coordinator 11s < outer checkout 16s).
fn stop(child: &Child) -> StopOutcome {
    stop_with_poll(child, Duration::from_secs(16), exited)
}

/// Send the last signal while the leader's PID is reserved, then reap it.
fn reap(child: &mut Child) -> Result<ExitStatus, CheckoutError> {
    let group = signal(child, Signal::KILL);
    if group.is_err() {
        child.kill()?;
    }
    let status = child.wait()?;
    group.map(|()| status)
}

/// Send a signal while the unreaped child still reserves the process-group ID.
fn signal(child: &Child, signal: Signal) -> Result<(), CheckoutError> {
    use rustix::io::{Errno, retry_on_intr};
    use rustix::process::{Pid, kill_process_group};
    match retry_on_intr(|| kill_process_group(Pid::from_child(child), signal)) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(Errno::PERM) => {
            only_zombies(child.id())?
                .then_some(())
                .ok_or(CheckoutError::ProcessGroupSignalFailed {
                    source: Errno::PERM,
                })
        }
        Err(source) => Err(CheckoutError::ProcessGroupSignalFailed { source }),
    }
}

/// Check whether a process group contains only unreaped zombies.
fn only_zombies(group: u32) -> Result<bool, CheckoutError> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pgid=,state="])
        .output()?;
    if !output.status.success() {
        return Err(CheckoutError::ProcessGroupInspectFailed {
            status: output.status.to_string(),
        });
    }
    let rows = str::from_utf8(&output.stdout)?;
    let mut observed = false;
    for row in rows.lines() {
        let mut columns = row.split_whitespace();
        let id = columns
            .next()
            .ok_or(CheckoutError::MissingProcessGroup)?
            .parse::<u32>()?;
        let state = columns.next().ok_or(CheckoutError::MissingProcessState)?;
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
fn bytes(mut file: File) -> Result<Vec<u8>, CheckoutError> {
    file.rewind()?;
    let mut out = Vec::new();
    file.read_to_end(&mut out)?;
    Ok(out)
}

/// Preserve the failure verdict while recovering a still-identifiable active image.
fn recover_after_failure(
    checkout: &Checkout,
    active: Option<&Active<'_>>,
    err: CheckoutError,
) -> CheckoutError {
    let recovery = match (active, err.is_recoverable()) {
        (Some(current), true) => match current.restore_active(checkout) {
            Ok(()) => RecoveryOutcome::Restored,
            Err(cleanup) => RecoveryOutcome::Failed(Box::new(cleanup)),
        },
        _ => RecoveryOutcome::NotAttempted,
    };
    let record = checkout
        .root()
        .join("target/verus-mutants/in-place-original.json");
    CheckoutError::CampaignRecovered {
        err: Box::new(err),
        record,
        recovery,
    }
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

/// Verified idle and hard wall-clock timeout budget (`0 < idle_millis <= hard_millis`).
#[verin::model]
#[verin::check(
    ZeroIdle,
    "timeout budget idle duration must be positive",
    exec = Self::check_positive_idle,
    spec = Self::spec_positive_idle
)]
#[verin::check(
    IdleExceedsHard,
    "timeout budget idle duration cannot exceed hard duration",
    exec = Self::check_ordered,
    spec = Self::spec_ordered
)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct TimeoutBudget {
    /// Maximum idle duration in milliseconds without new stdout output (`> 0`).
    idle_millis: u64,
    /// Maximum total wall-clock duration in milliseconds (`>= idle_millis`).
    hard_millis: u64,
}

verin::verus! {
    impl TimeoutBudget {
        /// Specification predicate enforcing `0 < idle_millis`.
        pub(crate) open spec fn spec_positive_idle(idle_millis: u64, _hard_millis: u64) -> bool {
            vstd::prelude::SpecOrd::spec_gt(idle_millis, 0u64)
        }

        /// Enforce `0 < idle_millis`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_positive_idle(idle_millis: &u64, _hard_millis: &u64) -> (out: bool)
            ensures
                out == Self::spec_positive_idle(*idle_millis, *_hard_millis),
        {
            *idle_millis > 0
        }

        /// Specification predicate enforcing `idle_millis <= hard_millis`.
        pub(crate) open spec fn spec_ordered(idle_millis: u64, hard_millis: u64) -> bool {
            vstd::prelude::SpecOrd::spec_le(idle_millis, hard_millis)
        }

        /// Enforce `idle_millis <= hard_millis`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_ordered(idle_millis: &u64, hard_millis: &u64) -> (out: bool)
            ensures
                out == Self::spec_ordered(*idle_millis, *hard_millis),
        {
            *idle_millis <= *hard_millis
        }

        /// Specification of the clamped idle duration in milliseconds.
        pub(crate) open spec fn spec_scaled_idle_millis(per_test_secs: u64) -> u64 {
            let idle_secs: u64 = if per_test_secs == 0u64 { 1u64 } else { per_test_secs };
            if idle_secs * 1_000 <= u64::MAX {
                (idle_secs * 1_000) as u64
            } else {
                u64::MAX
            }
        }

        /// Specification of the clamped and capped hard duration in milliseconds.
        pub(crate) open spec fn spec_scaled_hard_millis(
            per_test_secs: u64,
            count: u64,
            max_hard_secs: u64,
        ) -> u64 {
            let idle_secs: u64 = if per_test_secs == 0u64 { 1u64 } else { per_test_secs };
            let effective_count: u64 = if count == 0u64 { 1u64 } else { count };
            let cap_secs: u64 = if max_hard_secs > idle_secs { max_hard_secs } else { idle_secs };
            let hard_secs: u64 = if idle_secs * effective_count < cap_secs {
                (idle_secs * effective_count) as u64
            } else {
                cap_secs
            };
            if hard_secs * 1_000 <= u64::MAX {
                (hard_secs * 1_000) as u64
            } else {
                u64::MAX
            }
        }

        /// Build a validated timeout budget (`0 < idle <= hard`) from second bounds by clamping
        /// `per_test_secs` to at least 1 second and scaling by `count.max(1)` up to
        /// `max_hard_secs.max(idle)`.
        #[must_use]
        #[expect(
            clippy::option_if_let_else,
            reason = "Verus proof block matches checked_mul Option directly"
        )]
        pub(crate) fn from_scaled_secs(
            per_test_secs: u64,
            count: u64,
            max_hard_secs: u64,
        ) -> (result: Self)
            ensures
                vstd::prelude::SpecOrd::spec_gt(result.spec_idle_millis(), 0u64),
                vstd::prelude::SpecOrd::spec_le(result.spec_idle_millis(), result.spec_hard_millis()),
                result.spec_idle_millis() == Self::spec_scaled_idle_millis(per_test_secs),
                result.spec_hard_millis() == Self::spec_scaled_hard_millis(per_test_secs, count, max_hard_secs),
        {
            let idle_secs = if per_test_secs == 0 { 1 } else { per_test_secs };
            let effective_count = if count == 0 { 1 } else { count };
            let cap_secs = if max_hard_secs > idle_secs {
                max_hard_secs
            } else {
                idle_secs
            };
            let hard_secs = match idle_secs.checked_mul(effective_count) {
                Some(product) if product < cap_secs => product,
                _ => cap_secs,
            };
            #[expect(
                clippy::manual_unwrap_or,
                reason = "Verus proof block matches checked_mul directly"
            )]
            let idle_millis = match idle_secs.checked_mul(1_000) {
                Some(ms) => ms,
                None => u64::MAX,
            };
            #[expect(
                clippy::manual_unwrap_or,
                reason = "Verus proof block matches checked_mul directly"
            )]
            let hard_millis = match hard_secs.checked_mul(1_000) {
                Some(ms) => ms,
                None => u64::MAX,
            };
            proof {
                if let Some(product) = idle_secs.checked_mul(effective_count) {
                    if product < cap_secs {
                        assert(product >= idle_secs) by (nonlinear_arith)
                            requires
                                idle_secs >= 1u64,
                                effective_count >= 1u64,
                                product == idle_secs * effective_count;
                    }
                }
                assert(idle_secs <= hard_secs);
                assert(idle_millis > 0u64) by (nonlinear_arith)
                    requires
                        idle_secs >= 1u64,
                        idle_millis == idle_secs * 1_000 || idle_millis == u64::MAX;
                assert(idle_millis <= hard_millis) by (nonlinear_arith)
                    requires
                        idle_secs <= hard_secs,
                        idle_millis == idle_secs * 1_000 || idle_millis == u64::MAX,
                        hard_millis == hard_secs * 1_000 || hard_millis == u64::MAX,
                        idle_millis == u64::MAX ==> idle_secs * 1_000 > u64::MAX,
                        hard_millis == hard_secs * 1_000 ==> hard_secs * 1_000 <= u64::MAX;
            }
            #[expect(
                clippy::unwrap_used,
                reason = "Verus proves 0 < idle_millis <= hard_millis so try_new always returns Ok"
            )]
            Self::try_new(idle_millis, hard_millis).unwrap()
        }
    }
}

#[expect(
    clippy::multiple_inherent_impl,
    reason = "keep Duration accessors outside the Verus proof block"
)]
impl TimeoutBudget {
    /// Maximum total wall-clock duration regardless of output progress.
    pub(crate) const fn hard(self) -> Duration {
        Duration::from_millis(*self.hard_millis())
    }

    /// Maximum idle duration without new stdout output before timing out.
    pub(crate) const fn idle(self) -> Duration {
        Duration::from_millis(*self.idle_millis())
    }
}

/// Run a command while supervising its declared in-place mutations without a timeout.
pub(super) fn run(
    checkout: &Checkout,
    command: &mut Command,
    edits: &[Edit],
) -> Result<Output, CheckoutError> {
    command.env_remove("RTI_PARENT_EVIDENCE");
    checkout.watch.boundary(None)?;
    let journal = command
        .get_envs()
        .find(|(name, _)| *name == "RTI_RUN_DIR")
        .and_then(|(_, value)| value)
        .map(PathBuf::from)
        .map(|dir| crate::Journal::open(&dir, checkout.tree()))
        .transpose()?;
    let mut pending = BTreeMap::new();
    for edit in edits {
        if checkout.paths.optional(edit.path.as_path()) || pending.insert(&edit.id, edit).is_some()
        {
            return Err(CheckoutError::InvalidOrDuplicateMutation {
                id: edit.id.clone(),
            });
        }
    }
    let dir = tempfile::Builder::new().prefix("rti-").tempdir_in("/tmp")?;
    let socket = dir.path().join("hook");
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    let stdout = tempfile::tempfile()?;
    let error_file = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(error_file.try_clone()?));
    if !edits.is_empty() {
        command
            .env("VERUS_MUTANTS_LIFECYCLE", env::current_exe()?)
            .env(LIFECYCLE_SOCKET, &socket);
    }
    let mut child = command.process_group(0).spawn()?;
    let mut campaign = Campaign {
        checkout,
        pending,
        active: None,
        journal,
    };
    let completed = campaign.supervise(&listener, &child);
    drop(listener);
    let supervised_failed = matches!(
        completed,
        SupervisionOutcome::NeedsStop(Err(_)) | SupervisionOutcome::LostOwnership(_)
    );
    let ((), status) = match finish_supervised_child(&mut child, completed, stop) {
        Ok(pair) => pair,
        Err(diagnostic) => {
            let failure = if supervised_failed {
                recover_after_failure(checkout, campaign.active.as_ref(), diagnostic)
            } else {
                diagnostic
            };
            return checkout.watch.remember(Err(failure));
        }
    };
    let error_bytes = bytes(error_file);
    if let Some(active) = &campaign.active {
        // The runner can exit before the source watcher delivers its last write.
        checkout.watch.remember(active.confirm(
            checkout,
            SourceImage::EitherKnown,
            "at runner exit",
        ))?;
        checkout.watch.boundary(Some(active.access()))?;
        let stderr = checkout.watch.remember(error_bytes)?;
        return checkout
            .watch
            .remember(Err(CheckoutError::CampaignIncompleteActive {
                id: active.edit.id.clone(),
                pending: campaign.pending.len(),
                status: status.to_string(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            }));
    }
    if !campaign.pending.is_empty() {
        checkout.attest_post_run()?;
        let stderr = checkout.watch.remember(error_bytes)?;
        return checkout
            .watch
            .remember(Err(CheckoutError::CampaignIncompleteBetweenEdits {
                pending: campaign.pending.len(),
                status: status.to_string(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            }));
    }
    let output = bytes(stdout);
    checkout.attest_post_run()?;
    Ok(Output {
        status,
        stdout: checkout.watch.remember(output)?,
        stderr: checkout.watch.remember(error_bytes)?,
    })
}

/// Run a non-mutating command under checkout supervision with an idle and hard timeout budget
/// using an injectable exit-poll predicate.
fn run_with_timeout_with_poll(
    checkout: &Checkout,
    command: &mut Command,
    budget: TimeoutBudget,
    mut poll: impl FnMut(&Child) -> Result<bool, CheckoutError>,
) -> Result<TimedOutput, CheckoutError> {
    command.env_remove("RTI_PARENT_EVIDENCE");
    checkout.watch.boundary(None)?;
    let stdout = tempfile::tempfile()?;
    let error_file = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(error_file.try_clone()?));
    let mut child = command.process_group(0).spawn()?;
    let now = Instant::now();
    let hard_deadline = now.checked_add(budget.hard());
    let mut idle_deadline = now.checked_add(budget.idle());
    let mut last_bytes: u64 = 0;
    let completed = loop {
        if let Err(err) = checkout.watch.check(None) {
            break SupervisionOutcome::NeedsStop(Err(err));
        }
        match poll(&child) {
            Ok(true) => break SupervisionOutcome::Exited(SuperviseOutcome::Exited),
            Ok(false) => {}
            Err(err) if is_echild_error(&err) => break SupervisionOutcome::LostOwnership(err),
            Err(err) => break SupervisionOutcome::NeedsStop(Err(err)),
        }
        if let Ok(meta) = stdout.metadata()
            && meta.len() > last_bytes
        {
            last_bytes = meta.len();
            idle_deadline = Instant::now().checked_add(budget.idle());
        }
        let current = Instant::now();
        if hard_deadline.is_some_and(|limit| current >= limit)
            || idle_deadline.is_some_and(|limit| current >= limit)
        {
            break SupervisionOutcome::NeedsStop(Ok(SuperviseOutcome::TimedOut));
        }
        thread::sleep(Duration::from_millis(5));
    };
    let (outcome, status) = checkout
        .watch
        .remember(finish_supervised_child(&mut child, completed, stop))?;
    let stderr = bytes(error_file);
    let output = bytes(stdout);
    checkout.attest_post_run()?;
    let captured = Output {
        status,
        stdout: checkout.watch.remember(output)?,
        stderr: checkout.watch.remember(stderr)?,
    };
    Ok(match outcome {
        SuperviseOutcome::Exited => TimedOutput::Exited(captured),
        SuperviseOutcome::TimedOut => TimedOutput::TimedOut(captured),
    })
}

/// Run a non-mutating command under checkout supervision with an idle and hard timeout budget.
pub(super) fn run_with_timeout(
    checkout: &Checkout,
    command: &mut Command,
    budget: TimeoutBudget,
) -> Result<TimedOutput, CheckoutError> {
    run_with_timeout_with_poll(checkout, command, budget, exited)
}

/// Combine a supervision result with its process-group reap result so
/// supervision failures are never discarded behind a cleanup error.
pub(super) fn combine_supervision_and_reap<T>(
    supervised: Result<T, CheckoutError>,
    reaped: Result<ExitStatus, CheckoutError>,
) -> Result<(T, ExitStatus), CheckoutError> {
    match (supervised, reaped) {
        (Ok(outcome), Ok(status)) => Ok((outcome, status)),
        (Ok(_), Err(cleanup)) => Err(cleanup),
        (Err(err), Ok(_)) => Err(err),
        (Err(err), Err(cleanup)) => Err(CheckoutError::ProcessCleanupFailed {
            cleanup: Box::new(cleanup),
            err: Box::new(err),
        }),
    }
}

/// Outcome of supervising a process-group child, explicitly distinguishing leader
/// ownership loss (`ECHILD` from the leader `waitid` probe) from unrelated errors.
enum SupervisionOutcome<T> {
    /// The leader exited normally and still needs process-group cleanup and reaping.
    Exited(T),
    /// Supervision stopped early (timeout, interrupt, watch, or callback error) while the
    /// leader may still be running and owned by this process.
    NeedsStop(Result<T, CheckoutError>),
    /// Polling the leader child itself returned `ECHILD`, so this process no longer owns
    /// the leader PID/PGID and must neither signal nor reap it.
    LostOwnership(CheckoutError),
}

/// Stop (when needed) and reap a supervised child, skipping signaling and reaping only when
/// leader polling itself observed `ECHILD` ownership loss.
fn finish_supervised_child<T>(
    child: &mut Child,
    outcome: SupervisionOutcome<T>,
    stop_fn: impl FnOnce(&Child) -> StopOutcome,
) -> Result<(T, ExitStatus), CheckoutError> {
    match outcome {
        SupervisionOutcome::LostOwnership(err) => Err(err),
        SupervisionOutcome::Exited(value) => combine_supervision_and_reap(Ok(value), reap(child)),
        SupervisionOutcome::NeedsStop(supervised) => {
            let reaped = match stop_fn(child) {
                StopOutcome::Owned => reap(child),
                StopOutcome::LostOwnership => Err(CheckoutError::Errno(Errno::CHILD)),
            };
            combine_supervision_and_reap(supervised, reaped)
        }
    }
}

/// Run a non-mutating command in its own process group using an injectable exit-poll predicate.
fn run_bounded_with_poll(
    command: &mut Command,
    budget: TimeoutBudget,
    mut poll: impl FnMut(&Child) -> Result<bool, CheckoutError>,
) -> Result<TimedOutput, CheckoutError> {
    command.env_remove("RTI_PARENT_EVIDENCE");
    let stdout = tempfile::tempfile()?;
    let error_file = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(error_file.try_clone()?));
    let mut child = command.process_group(0).spawn()?;
    let now = Instant::now();
    let hard_deadline = now.checked_add(budget.hard());
    let mut idle_deadline = now.checked_add(budget.idle());
    let mut last_bytes: u64 = 0;
    let completed = loop {
        if let Err(err) = interruption() {
            break SupervisionOutcome::NeedsStop(Err(err));
        }
        match poll(&child) {
            Ok(true) => break SupervisionOutcome::Exited(SuperviseOutcome::Exited),
            Ok(false) => {}
            Err(err) if is_echild_error(&err) => break SupervisionOutcome::LostOwnership(err),
            Err(err) => break SupervisionOutcome::NeedsStop(Err(err)),
        }
        if let Ok(meta) = stdout.metadata()
            && meta.len() > last_bytes
        {
            last_bytes = meta.len();
            idle_deadline = Instant::now().checked_add(budget.idle());
        }
        let current = Instant::now();
        if hard_deadline.is_some_and(|limit| current >= limit)
            || idle_deadline.is_some_and(|limit| current >= limit)
        {
            break SupervisionOutcome::NeedsStop(Ok(SuperviseOutcome::TimedOut));
        }
        thread::sleep(Duration::from_millis(5));
    };
    let (outcome, status) = finish_supervised_child(&mut child, completed, stop)?;
    let captured = Output {
        status,
        stdout: bytes(stdout)?,
        stderr: bytes(error_file)?,
    };
    Ok(match outcome {
        SuperviseOutcome::TimedOut => TimedOutput::TimedOut(captured),
        SuperviseOutcome::Exited => TimedOutput::Exited(captured),
    })
}

/// Run a non-mutating command in its own process group with interrupt polling and idle/hard timeouts.
#[expect(
    clippy::redundant_pub_crate,
    reason = "re-exported to sibling modules by the checkout facade"
)]
pub(crate) fn run_bounded(
    command: &mut Command,
    budget: TimeoutBudget,
) -> Result<TimedOutput, CheckoutError> {
    run_bounded_with_poll(command, budget, exited)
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
    use std::fs::TryLockError;
    use std::io::{Read as _, Write as _};
    use std::os::fd::OwnedFd;
    use std::path::Path;
    use std::process::Stdio;
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};
    use std::{io::ErrorKind, process, ptr, slice};

    /// Construct a valid fixture edit from primitive span and UTF-8 text slices.
    pub(super) fn fixture_edit(
        name: &str,
        path: &str,
        start: usize,
        end: usize,
        original: &str,
        replacement: &str,
    ) -> Edit {
        Edit {
            id: MutantId::try_new(name.to_owned()).expect("valid fixture mutant ID"),
            path: SourcePath::try_new(path.to_owned()).expect("valid fixture source path"),
            substitution: Arc::new(
                SourceSubstitution::try_new(
                    EditSpan::try_new(start, end).expect("valid fixture span"),
                    original.to_owned(),
                    replacement.to_owned(),
                )
                .expect("valid fixture substitution"),
            ),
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
            assert!(matches!(
                interruption().expect_err("cancellation must latch"),
                super::CheckoutError::Interrupted
            ));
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
        if mode == "unknown-phase" {
            let mut stream =
                UnixStream::connect(env::var_os(LIFECYCLE_SOCKET).expect("supervisor socket"))
                    .expect("connected");
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("bounded fixture acknowledgement");
            serde_json::to_writer(&stream, &["bogus", id.as_str()]).expect("request");
            stream.shutdown(Shutdown::Write).expect("complete request");
            let mut reply = String::new();
            stream.read_to_string(&mut reply).expect("error reply");
            assert_eq!(reply, format!("unexpected bogus for {id}"));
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
        fixture.write("input", b"original");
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
        assert!(!super::only_zombies(child.id()).expect("live process group"));
        drop(child.stdin.take());
        let pid = Pid::from_child(&child);
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        retry_on_intr(|| waitid(WaitId::Pid(pid), options)).expect("child exited");
        assert!(super::exited(&child).expect("exited child"));
        assert!(super::only_zombies(child.id()).expect("exited process group"));

        let ordinary_file = fs::File::open(checkout.root().join("Cargo.toml")).expect("manifest");
        let invalid = UnixListener::from(OwnedFd::from(ordinary_file));
        let expected = invalid.accept().expect_err("file is not a socket");
        let error = campaign.supervise(&invalid, &child);
        let folder = tempfile::tempdir_in("/tmp").expect("short socket directory");
        let listener = UnixListener::bind(folder.path().join(name)).expect("socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        assert!(matches!(
            campaign.supervise(&listener, &child),
            super::SupervisionOutcome::Exited(())
        ));
        // Independent OS observation after the supervisor has noticed completion.
        let reserved = waitid(WaitId::Pid(pid), options);
        let status = child.wait().expect("reap the reserved group leader");
        assert!(matches!(
            error,
            super::SupervisionOutcome::NeedsStop(Err(super::CheckoutError::Io(err)))
                if err.kind() == expected.kind()
        ));
        assert!(reserved.expect("the leader was still waitable").is_some());
        assert!(status.success());
        // Polling an already-reaped leader returns real kernel ECHILD -> LostOwnership.
        assert!(matches!(
            campaign.supervise(&listener, &child),
            super::SupervisionOutcome::LostOwnership(super::CheckoutError::Errno(
                super::Errno::CHILD
            ))
        ));
        // Non-ECHILD poll errors classify as NeedsStop rather than LostOwnership.
        assert!(matches!(
            campaign.supervise_with_poll(&listener, &child, |_| {
                Err(super::CheckoutError::Errno(super::Errno::INVAL))
            }),
            super::SupervisionOutcome::NeedsStop(Err(super::CheckoutError::Errno(
                super::Errno::INVAL
            )))
        ));
        request_progress(&mut campaign, &listener, name);
    }

    /// Send one serialized lifecycle payload over a Unix socket pair and return both supervisor error and wire reply.
    fn send_lifecycle_payload(
        campaign: &mut super::Campaign<'_>,
        payload: &[u8],
    ) -> (Result<(), super::CheckoutError>, String) {
        let (conn, mut client_peer) = UnixStream::pair().expect("lifecycle socket pair");
        thread::scope(|scope| {
            let client = scope.spawn(|| {
                client_peer
                    .write_all(payload)
                    .expect("send lifecycle payload");
                client_peer
                    .shutdown(Shutdown::Write)
                    .expect("complete lifecycle payload");
                let mut reply = String::new();
                let _bytes = client_peer.read_to_string(&mut reply).expect("read reply");
                reply
            });
            let result = campaign.serve(conn);
            let reply = client.join().expect("lifecycle client");
            (result, reply)
        })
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
            assert!(matches!(
                refused,
                super::CheckoutError::UnexpectedMutantId { id } if id.as_inner() == name
            ));
            writer.join().expect("fragment writer");
        });
        let (malformed_res, malformed_reply) =
            send_lifecycle_payload(campaign, br#"["prepare","bad id"]"#);
        let rejected = malformed_res.expect_err("malformed mutant ID must fail");
        assert!(matches!(rejected, super::CheckoutError::Json(_)));
        assert!(!malformed_reply.is_empty(), "decode error reply");
        assert_eq!(malformed_reply, crate::format_error_chain(&rejected));
        let bogus_payload = serde_json::to_vec(&("bogus", name)).expect("unknown phase payload");
        let (inactive_err, inactive_reply) = send_lifecycle_payload(campaign, &bogus_payload);
        assert!(matches!(
            inactive_err.expect_err("inactive unknown phase must fail"),
            super::CheckoutError::UnknownLifecyclePhase { id, phase } if id.as_inner() == name && phase == "bogus"
        ));
        assert_eq!(inactive_reply, format!("unexpected bogus for {name}"));
        let edit = fixture_edit(name, "input", 0, 8, "original", name);
        let mut active_campaign = super::Campaign {
            checkout: campaign.checkout,
            pending: super::BTreeMap::from([(&edit.id, &edit)]),
            active: None,
            journal: None,
        };
        let prepare_payload = serde_json::to_vec(&("prepare", name)).expect("prepare payload");
        let (prep_res, prep_reply) = send_lifecycle_payload(&mut active_campaign, &prepare_payload);
        prep_res.expect("prepare activates mutant");
        assert_eq!(prep_reply, "ok");
        let other_id = format!("{name}-other");
        let other_payload = serde_json::to_vec(&("bogus", &other_id)).expect("other payload");
        let (other_err, other_reply) = send_lifecycle_payload(&mut active_campaign, &other_payload);
        assert!(matches!(
            other_err.expect_err("mismatched active unknown phase must fail"),
            super::CheckoutError::UnknownLifecyclePhase { id, phase } if id.as_inner() == &other_id && phase == "bogus"
        ));
        assert_eq!(other_reply, format!("unexpected bogus for {other_id}"));
        let (active_err, active_reply) =
            send_lifecycle_payload(&mut active_campaign, &bogus_payload);
        assert!(matches!(
            active_err.expect_err("active unknown phase must fail"),
            super::CheckoutError::OutOfOrderUnknownLifecyclePhase { id, phase } if id.as_inner() == name && phase == "bogus"
        ));
        assert_eq!(active_reply, format!("out-of-order bogus for {name}"));
        // The listening socket is a real file descriptor whose read fails independently of readiness.
        let file = listener.try_clone().expect("listener copy");
        let mut invalid = UnixStream::from(OwnedFd::from(file));
        let read_error = invalid
            .read(&mut [0])
            .expect_err("listening socket is not connected");
        assert!(matches!(
            campaign.serve(invalid).expect_err("permanent read failure"),
            super::CheckoutError::LifecycleCallbackRead { source }
                if source.kind() == read_error.kind()
        ));
        let foreign = campaign.checkout.root().join("unapproved-write");
        thread::scope(|scope| {
            let writer = scope.spawn(|| {
                thread::sleep(Duration::from_millis(250));
                fs::write(&foreign, b"edit").expect("unapproved write");
            });
            let (waiting, _silent_peer) = UnixStream::pair().expect("pending request");
            assert!(matches!(
                campaign
                    .serve(waiting)
                    .expect_err("unexpected write during request"),
                super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail))
                    if detail.contains("unapproved-write")
            ));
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
            let edit = fixture_edit(name, "input", 0, 1, "\0", "\x01");
            let edits = if scenario == "foreign-child" {
                slice::from_ref(&edit)
            } else {
                &[]
            };
            let result = run(&snapshot, &mut child, edits);
            if scenario == "foreign-child" {
                assert!(matches!(
                    result.expect_err("unexpected write"),
                    super::CheckoutError::CampaignRecovered {
                        err,
                        record,
                        recovery: super::RecoveryOutcome::NotAttempted,
                    } if matches!(
                        *err,
                        super::CheckoutError::Failure(super::CheckoutFailure::Superseded(_))
                    ) && record.ends_with("in-place-original.json")
                ));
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
            [
                super::LifecyclePhase::Prepare,
                super::LifecyclePhase::Applied,
                super::LifecyclePhase::Restoring,
                super::LifecyclePhase::Restored,
            ]
            .map(|phase| (Some(phase.as_str().into()), Some("input".into())))
        );
    }

    /// Inspect the working files after a superseded test campaign.
    fn confirm_recovery(fixture: &Fixture, scenario: &str, err: &super::CheckoutError) {
        if scenario == "conflicting-edit" {
            assert_eq!(
                fs::read(fixture.paths.root.join("input")).expect("new source"),
                b"new source"
            );
        }
        if scenario == "foreign" {
            assert!(
                matches!(
                    err,
                    super::CheckoutError::CampaignRecovered {
                        err: inner,
                        record,
                        recovery: super::RecoveryOutcome::Restored,
                    } if !inner.to_string().is_empty()
                        && record.ends_with("in-place-original.json")
                ),
                "{err}"
            );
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

    /// Verify un-reaped vs reaped recovery behavior across all active mutation phases.
    fn check_recovery_phases(
        fixture: &Fixture,
        checkout: &super::Checkout,
        active: &mut super::Active<'_>,
        input: &Path,
        name: &str,
    ) {
        use crate::checkout::WatchBoundaryPhase;

        let missing_marker = || super::CheckoutError::WatchBoundaryNoMarker {
            phase: WatchBoundaryPhase::SourceCheck,
        };
        let unreaped = super::CheckoutError::ProcessCleanupFailed {
            cleanup: Box::new(super::CheckoutError::Io(super::Error::other("reap failed"))),
            err: Box::new(missing_marker()),
        };
        assert!(matches!(
            super::recover_after_failure(checkout, Some(active), unreaped),
            super::CheckoutError::CampaignRecovered {
                err,
                record,
                recovery: super::RecoveryOutcome::NotAttempted,
            } if matches!(
                err.as_ref(),
                super::CheckoutError::ProcessCleanupFailed {
                    cleanup: _cleanup,
                    err: inner,
                } if matches!(
                    inner.as_ref(),
                    super::CheckoutError::WatchBoundaryNoMarker {
                        phase: WatchBoundaryPhase::SourceCheck,
                    }
                )
            ) && record.ends_with("in-place-original.json")
        ));
        assert_eq!(fs::read(input).expect("mutation retained"), name.as_bytes());
        for phase in [
            super::Phase::Applying,
            super::Phase::Checking,
            super::Phase::Restoring,
        ] {
            active.phase = phase;
            fixture.write("input", name.as_bytes());
            assert!(matches!(
                super::recover_after_failure(checkout, Some(active), missing_marker()),
                super::CheckoutError::CampaignRecovered {
                    err,
                    record,
                    recovery: super::RecoveryOutcome::Restored,
                } if matches!(
                    *err,
                    super::CheckoutError::WatchBoundaryNoMarker {
                        phase: WatchBoundaryPhase::SourceCheck,
                    }
                ) && record.ends_with("in-place-original.json")
            ));
            assert_eq!(fs::read(input).expect("source restored"), b"original");
        }
    }

    /// Both parts of the recovery witness are required on the opened file.
    fn recovery_descriptor(name: &str) {
        use crate::checkout::CheckoutFailure;
        let fixture = Fixture::create();
        fixture.write("input", b"original");
        fixture.write("replacement", name.as_bytes());
        let checkout = checkout(&fixture);
        let edit = fixture_edit(name, "input", 0, 8, "original", name);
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
        assert!(matches!(
            check(&input).expect_err("changed bytes"),
            super::CheckoutError::RecoverySourceChanged { path } if path == input
        ));
        assert!(matches!(
            check(&replacement).expect_err("changed inode"),
            super::CheckoutError::RecoverySourceChanged { path } if path == replacement
        ));
        fixture.write("input", name.as_bytes());
        assert!(!check(&input).expect("matching mutant descriptor"));
        active
            .confirm(&checkout, super::SourceImage::EitherKnown, "at runner exit")
            .expect("known mutant at runner exit");
        check_recovery_phases(&fixture, &checkout, &mut active, &input, name);
        recovery_record(&checkout, &active);
        assert!(matches!(
            active
                .confirm(&checkout, super::SourceImage::Mutated, "applied")
                .expect_err("the runner did not replace the original"),
            super::CheckoutError::IncompleteSourceBytes { detail }
                if detail.contains("applied bytes differ")
        ));
        fixture.write("input", b"a competing save");
        let changed = if let super::CheckoutError::Failure(CheckoutFailure::Superseded(detail)) =
            active
                .confirm(&checkout, super::SourceImage::EitherKnown, "at runner exit")
                .expect_err("external bytes displace both known source images")
        {
            Some(detail)
        } else {
            None
        }
        .expect("expected CheckoutFailure::Superseded");
        assert!(matches!(
            checkout.watch.failure(changed),
            CheckoutFailure::Superseded(_)
        ));
        fs::remove_file(&input).expect("remove captured source");
        assert!(matches!(
            active
                .confirm(&checkout, super::SourceImage::Original, "restored")
                .expect_err("captured source disappeared"),
            super::CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                if detail.starts_with("superseded: source path input disappeared")
        ));
        assert!(matches!(
            checkout.finish_attested(),
            Err(CheckoutFailure::Superseded(_))
        ));
        confirm_path_changes(name);
    }

    /// Distinguish inode replacement, non-directory parents, and symlink loops during confirmation.
    fn confirm_path_changes(name: &str) {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::create();
        fixture.write("nested/input", b"original");
        let checkout = checkout(&fixture);
        let edit = fixture_edit(name, "nested/input", 0, 8, "original", name);
        let active = prepared(&checkout, &edit).expect("prepare nested witness");
        let replacement = fixture.paths.root.join("target/replacement");
        fs::write(&replacement, b"original").expect("same-byte replacement");
        fs::rename(&replacement, fixture.paths.root.join("nested/input"))
            .expect("replace nested inode");
        assert!(matches!(
            active
                .confirm(&checkout, super::SourceImage::Original, "restored")
                .expect_err("replaced inode with unchanged bytes"),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail))
                if detail.contains("ceased to be a regular source file")
        ));
        let parent = fixture.paths.root.join("nested");
        fs::remove_dir_all(&parent).expect("remove nested directory");
        fs::write(&parent, b"regular file").expect("replace parent with file");
        assert!(matches!(
            active
                .confirm(&checkout, super::SourceImage::Original, "restored")
                .expect_err("non-directory parent"),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail))
                if detail.starts_with("superseded: source path nested/input changed")
        ));
        fs::remove_file(&parent).expect("remove blocking file");
        symlink("nested", &parent).expect("self-referential parent link");
        assert!(matches!(
            active
                .confirm(&checkout, super::SourceImage::Original, "restored")
                .expect_err("symlink loop parent"),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail))
                if detail.starts_with("superseded: source path nested/input changed")
        ));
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
        let err =
            super::Active::confirm_recovery_descriptor(&directory, "in-place.lock", &opened_lock);
        assert!(matches!(
            err,
            Err(super::CheckoutError::RecoveryEntryChanged { name }) if name == "in-place.lock"
        ));
        drop((opened_lock, initial_lock));
        let lock = fs::File::create(&lock_path).expect("restored runner lock file");
        for (file, original) in [("other", "original"), ("input", "different")] {
            let foreign = json!({"file": file, "original": original}).to_string();
            fs::write(&record, &foreign).expect("foreign recovery record");
            assert!(matches!(
                active.restore_active(checkout),
                Err(super::CheckoutError::RecoveryRecordMismatch)
            ));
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
        assert!(matches!(
            active
                .restore_active(checkout)
                .expect_err("oversized recovery record"),
            super::CheckoutError::RecoveryRecordTooLarge
        ));
        assert_eq!(
            fs::read_to_string(&record).expect("oversized record preserved"),
            bounded
        );
        fs::write(&record, matching).expect("matching recovery record");
        let input = checkout.root().join(&active.edit.path);
        fs::write(&input, &active.mutated).expect("apply fixture mutation");
        lock.try_lock().expect("simulated runner still owns lock");
        let locked = active.restore_active(checkout);
        assert!(matches!(
            locked,
            Err(super::CheckoutError::TryLock(TryLockError::WouldBlock))
        ));
        assert_eq!(fs::read(&input).expect("locked source"), active.mutated);
        assert_eq!(
            fs::read_to_string(&record).expect("locked record"),
            matching
        );
        lock.unlock().expect("release simulated runner lock");
        drop(lock);
        active.restore_active(checkout).expect("clear record");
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
                String::from("original"),
                String::from("mutated"),
            ),
            Err(SourceSubstitutionError::WidthMismatch)
        );
        assert_eq!(
            SourceSubstitution::try_new(
                EditSpan::try_new(0, 8).expect("valid span"),
                String::from("original"),
                String::from("original"),
            ),
            Err(SourceSubstitutionError::Unchanged)
        );
    }

    /// Evaluate each runner outcome against a fresh checkout.
    fn check_scenarios(name: &str) {
        for scenario in [
            "valid",
            "missing",
            "unknown-phase",
            "before-prepare",
            "wrong-id",
            "duplicate",
            "omit-write",
            "exit-active",
            "replace-inode",
            "foreign",
            "conflicting-edit",
            "wrong-order",
            "omit-restore",
        ] {
            let fixture = Fixture::create();
            fixture.write("input", b"original");
            let snapshot = checkout(&fixture);
            let mut edit = fixture_edit(name, "input", 0, 8, "original", "mutated");
            let journal_dir = fixture.paths.root.join("target/campaign-journal");
            if scenario == "valid" {
                fs::create_dir_all(&journal_dir).expect("create run directory");
                crate::Journal::create(&journal_dir, snapshot.tree()).expect("journal");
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
                assert!(matches!(
                    run_one(slice::from_ref(&edit)).expect_err("output path"),
                    super::CheckoutError::InvalidOrDuplicateMutation { id }
                        if id.as_inner() == name
                ));
                let duplicate = [
                    fixture_edit(name, "input", 0, 8, "original", "mutated"),
                    fixture_edit(name, "input", 0, 8, "original", "mutated"),
                ];
                assert!(matches!(
                    run_one(&duplicate).expect_err("duplicate identity"),
                    super::CheckoutError::InvalidOrDuplicateMutation { id }
                        if id.as_inner() == name
                ));
                check_substitution_rejections();
                let out_of_bounds = fixture_edit(name, "input", 0, 9, "original!", "mutated");
                assert!(matches!(
                    run_one(slice::from_ref(&out_of_bounds)).expect_err("invalid original span"),
                    super::CheckoutError::CampaignRecovered {
                        err,
                        record,
                        recovery: super::RecoveryOutcome::NotAttempted,
                    } if matches!(
                        err.as_ref(),
                        super::CheckoutError::InvalidEditSpanOrBytes { id }
                            if id.as_inner() == name
                    ) && record.ends_with("in-place-original.json")
                ));
            } else {
                let err = run_one(slice::from_ref(&edit)).expect_err("incomplete campaign");
                assert_scenario_error(scenario, &err, name);
                confirm_recovery(&fixture, scenario, &err);
                if scenario == "missing" {
                    use crate::checkout::CheckoutFailure;
                    let failure = snapshot
                        .finish_attested()
                        .expect_err("an incomplete campaign cannot attest the checkout");
                    assert!(matches!(
                        failure,
                        CheckoutFailure::Incomplete(detail) if detail.contains("between edits")
                    ));
                }
            }
        }
    }

    /// Match each protocol-violation scenario against its concrete `CheckoutError` variant.
    #[expect(
        clippy::rest_pattern_accessible_field,
        reason = "scenario verification checks the error variant and primary identifier"
    )]
    fn assert_scenario_error(scenario: &str, err: &super::CheckoutError, name: &str) {
        use super::{CheckoutError, CheckoutFailure};
        let matched = match (scenario, err) {
            ("missing", CheckoutError::CampaignIncompleteBetweenEdits { pending: 1, .. }) => true,
            ("exit-active", CheckoutError::CampaignIncompleteActive { id, .. }) => {
                id.as_inner() == name
            }
            (
                _,
                CheckoutError::CampaignRecovered {
                    err: inner, record, ..
                },
            ) if record.ends_with("in-place-original.json") => match (scenario, inner.as_ref()) {
                ("unknown-phase", CheckoutError::UnknownLifecyclePhase { id, phase }) => {
                    id.as_inner() == name && phase == "bogus"
                }
                ("before-prepare", CheckoutError::UnexpectedLifecyclePhase { id, .. })
                | ("duplicate" | "wrong-order", CheckoutError::OutOfOrderLifecycle { id, .. }) => {
                    id.as_inner() == name
                }
                ("wrong-id", CheckoutError::UnexpectedMutantId { id }) => {
                    id.as_inner() == "unlisted"
                }
                ("omit-write", CheckoutError::IncompleteSourceBytes { detail }) => {
                    detail.contains("applied bytes differ")
                }
                ("omit-restore", CheckoutError::IncompleteSourceBytes { detail }) => {
                    detail.contains("restored bytes differ")
                }
                (
                    "replace-inode" | "foreign" | "conflicting-edit",
                    CheckoutError::Failure(CheckoutFailure::Superseded(_)),
                ) => true,
                _ => false,
            },
            _ => false,
        };
        assert!(matched, "{scenario}: {err}");
    }

    #[test]
    #[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
    fn assert_leader_forwards_sigterm_to_isolated_descendant() {
        use rustix::io::retry_on_intr;
        use rustix::process::{Pid, Signal, kill_process_group};
        use std::os::unix::process::CommandExt as _;
        use std::path::PathBuf;

        let ready = PathBuf::from(env::var_os("RTI_TEST_READY_FILE").expect("ready env"));
        let desc_file = PathBuf::from(env::var_os("RTI_TEST_DESC_PID_FILE").expect("desc env"));
        let forwarded =
            PathBuf::from(env::var_os("RTI_TEST_FORWARDED_FILE").expect("forwarded env"));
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
            // Sleep 40ms before forwarding so an immediate SIGKILL would kill this leader before cleanup.
            thread::sleep(Duration::from_millis(40));
        }
        let _killed = retry_on_intr(|| kill_process_group(Pid::from_child(&desc), Signal::KILL));
        let _reaped = desc.wait();
        assert!(received, "leader must receive SIGTERM before forwarding");
        fs::write(&forwarded, b"forwarded").expect("write forwarded marker");
    }

    #[test]
    #[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
    fn assert_run_bounded_returns_interrupted_on_sigterm() {
        let sleep_secs = env::var("RTI_TEST_SLEEP_SECS").unwrap_or_else(|_| String::from("5"));
        let budget_secs: u64 = env::var("RTI_TEST_BUDGET_SECS")
            .ok()
            .and_then(|raw| raw.parse().ok())
            .unwrap_or(5);
        let latched = arm_interrupts().expect("register interrupt handler");
        let dir = tempfile::tempdir().expect("signal probe tempdir");
        let ready = dir.path().join("ready");
        let marker = dir.path().join("term-received");
        let ready_watch = ready.clone();
        let pid = process::id().to_string();
        let started = Instant::now();
        let outcome = thread::scope(|scope| {
            let sender = scope.spawn(move || {
                let wait_start = Instant::now();
                while !ready_watch.exists() && wait_start.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    Command::new("/bin/kill")
                        .args(["-TERM", &pid])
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
                "trap 'printf term > \"$2\"; exit 0' TERM; sleep \"$3\" & : > \"$1\"; wait",
                "_",
            ])
            .arg(&ready)
            .arg(&marker)
            .arg(&sleep_secs);
            let result = super::run_bounded(
                &mut cmd,
                super::TimeoutBudget::from_scaled_secs(budget_secs, 1, budget_secs),
            );
            sender.join().expect("signal sender finished");
            result
        });
        assert!(matches!(outcome, Err(super::CheckoutError::Interrupted)));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "interrupted run_bounded must stop child well before sleep/timeout",
        );
        assert_eq!(
            fs::read(&marker).expect("child must receive SIGTERM during stop"),
            b"term"
        );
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

    /// Evidence for `combine_supervision_and_reap`.
    mod combine_supervision_and_reap {
        #![expect(
            clippy::expect_used,
            reason = "pure error-combination fixtures assert exact outcomes"
        )]
        use super::super::{CheckoutError, combine_supervision_and_reap};
        use std::io;
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::ExitStatus;

        #[test]
        fn preserves_outcome_and_status_when_both_succeed() {
            const OUTCOME_TAG: u8 = 42;

            let status = ExitStatus::from_raw(0);
            let (outcome, reaped) =
                combine_supervision_and_reap(Ok("exited"), Ok(status)).expect("both ok");
            assert_eq!(outcome, "exited");
            assert_eq!(reaped, status);

            let nonzero = ExitStatus::from_raw(7 << 8);
            let (timed, reaped_nonzero) =
                combine_supervision_and_reap(Ok(OUTCOME_TAG), Ok(nonzero))
                    .expect("both ok nonzero");
            assert_eq!(timed, OUTCOME_TAG);
            assert_eq!(reaped_nonzero, nonzero);
        }

        #[test]
        fn returns_cleanup_error_when_supervision_succeeded() {
            let err = combine_supervision_and_reap(
                Ok("exited"),
                Err(CheckoutError::Io(io::Error::other("reap failed"))),
            )
            .expect_err("reap failure must surface");
            assert!(matches!(
                &err,
                CheckoutError::Io(io_err) if io_err.to_string() == "reap failed"
            ));
        }

        #[test]
        fn returns_primary_supervision_error_when_reap_succeeded() {
            let err = combine_supervision_and_reap::<()>(
                Err(CheckoutError::Interrupted),
                Ok(ExitStatus::from_raw(0)),
            )
            .expect_err("supervision failure must surface");
            assert!(matches!(err, CheckoutError::Interrupted));
        }

        #[test]
        fn combines_both_errors_into_process_cleanup_failed_without_swapping() {
            let combined = combine_supervision_and_reap::<()>(
                Err(CheckoutError::Interrupted),
                Err(CheckoutError::Io(io::Error::other("wait failed"))),
            )
            .expect_err("dual failure must produce ProcessCleanupFailed");
            assert!(matches!(
                &combined,
                CheckoutError::ProcessCleanupFailed { cleanup, err }
                    if matches!(cleanup.as_ref(), CheckoutError::Io(io_err) if io_err.to_string() == "wait failed")
                        && matches!(err.as_ref(), CheckoutError::Interrupted)
            ));
            let chain = crate::format_error_chain(&combined);
            assert_eq!(
                chain,
                "process cleanup failed: wait failed: incomplete: RTI interrupted"
            );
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

        /// Dropping `RecoveryLock` must unlock the OFD even while a duplicated descriptor stays open.
        #[test]
        #[expect(clippy::expect_used, reason = "fixture setup must succeed")]
        fn releases_recovery_lock_despite_inherited_descriptor() {
            use crate::checkout::CheckoutError;
            use crate::checkout::test_support::{Fixture, checkout};
            use std::fs::TryLockError;

            let fixture = Fixture::create();
            let snapshot = checkout(&fixture);
            let directory = super::super::Active::open_recovery_directory(snapshot.root())
                .expect("open recovery state")
                .expect("recovery state exists");
            let held = super::super::Active::lock_recovery(&directory)
                .expect("acquire initial recovery lock");
            let inherited = held.0.try_clone().expect("duplicate open file description");
            assert!(matches!(
                super::super::Active::lock_recovery(&directory),
                Err(CheckoutError::TryLock(TryLockError::WouldBlock))
            ));
            drop(held);
            let reacquired = super::super::Active::lock_recovery(&directory)
                .expect("drop must unlock flock despite duplicated open file description");
            drop((reacquired, inherited));
        }

        #[test]
        #[expect(clippy::expect_used, reason = "fixture setup must succeed")]
        fn attests_normal_exit_without_os_events() {
            use super::super::run;
            use crate::checkout::test_support::{
                Fixture, with_silent_watch, with_silent_watch_on_marker,
            };
            use crate::checkout::{CheckoutError, CheckoutFailure};
            use notify::event::{DataChange, ModifyKind};
            use notify::{Event, EventKind};
            use std::process::Command;

            let clean_fixture = Fixture::create();
            clean_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            with_silent_watch(&clean_fixture, &[], |snapshot, _send| {
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "printf clean-ok"]);
                let out = run(snapshot, &mut cmd, &[]).expect("clean run");
                assert!(out.status.success());
                assert_eq!(out.stdout, b"clean-ok");
            });

            let edit_fixture = Fixture::create();
            edit_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            with_silent_watch(&edit_fixture, &[], |snapshot, _send| {
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "printf 'altered' > \"$1\"", "_"])
                    .arg(edit_fixture.paths.root.join("src/lib.rs"));
                let err = run(snapshot, &mut cmd, &[]).expect_err("silent content edit must fail");
                assert!(matches!(
                    err,
                    CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                        if detail.contains("src/lib.rs")
                ));
                assert!(matches!(
                    snapshot.check(),
                    Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                ));
            });

            let swap_fixture = Fixture::create();
            swap_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            with_silent_watch(&swap_fixture, &[], |snapshot, _send| {
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "cp \"$1\" \"$2\" && mv \"$2\" \"$1\"", "_"])
                    .arg(swap_fixture.paths.root.join("src/lib.rs"))
                    .arg(swap_fixture.paths.root.join("target/replaced.rs"));
                let err = run(snapshot, &mut cmd, &[]).expect_err("same-byte swap must fail");
                assert!(matches!(
                    err,
                    CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                        if detail.contains("captured file identity")
                ));
                assert!(matches!(
                    snapshot.check(),
                    Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                ));
            });

            let trail_fixture = Fixture::create();
            trail_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            let trail_target = trail_fixture.paths.root.join("src/lib.rs");
            with_silent_watch_on_marker(
                &trail_fixture,
                &[],
                move |marker_index, _marker, sender| {
                    if marker_index == 2 {
                        let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                            ModifyKind::Data(DataChange::Content),
                        ))
                        .add_path(trail_target.clone())));
                    }
                },
                |snapshot, _send| {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", "printf clean"]);
                    let err = run(snapshot, &mut cmd, &[])
                        .expect_err("trailing post-run boundary event must fail");
                    assert!(matches!(
                        err,
                        CheckoutError::Failure(CheckoutFailure::Superseded(_))
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                },
            );
        }

        #[test]
        #[expect(clippy::expect_used, reason = "fixture setup must succeed")]
        fn attests_incomplete_between_edits_without_os_events() {
            use super::super::run;
            use super::super::test_support::fixture_edit;
            use crate::checkout::test_support::{Fixture, with_silent_watch};
            use crate::checkout::{CheckoutError, CheckoutFailure};
            use std::process::Command;
            use std::slice;

            let clean_fixture = Fixture::create();
            clean_fixture.write("input", b"original");
            clean_fixture.write("other.rs", b"pub fn other() {}\n");
            with_silent_watch(&clean_fixture, &[], |snapshot, _send| {
                let edit = fixture_edit("pending-clean", "input", 0, 8, "original", "mutated");
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "printf early-exit"]);
                let err = run(snapshot, &mut cmd, slice::from_ref(&edit))
                    .expect_err("early exit with pending edits must fail");
                assert!(matches!(
                    err,
                    CheckoutError::CampaignIncompleteBetweenEdits {
                        pending: 1,
                        status,
                        stderr,
                    } if !status.is_empty() && stderr.is_empty()
                ));
                assert!(matches!(
                    snapshot.check(),
                    Err(CheckoutError::Failure(CheckoutFailure::Incomplete(_)))
                ));
            });

            let tamper_fixture = Fixture::create();
            tamper_fixture.write("input", b"original");
            tamper_fixture.write("other.rs", b"pub fn other() {}\n");
            with_silent_watch(&tamper_fixture, &[], |snapshot, _send| {
                let edit = fixture_edit("pending-tamper", "input", 0, 8, "original", "mutated");
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "printf 'tampered' > \"$1\"", "_"])
                    .arg(tamper_fixture.paths.root.join("other.rs"));
                let err = run(snapshot, &mut cmd, slice::from_ref(&edit))
                    .expect_err("silent tamper before early exit must fail Superseded");
                assert!(matches!(
                    err,
                    CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                        if detail.contains("other.rs")
                ));
                assert!(matches!(
                    snapshot.check(),
                    Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                ));
            });
        }

        #[test]
        #[expect(clippy::expect_used, reason = "fixture setup must succeed")]
        fn attests_incomplete_active_boundary_without_os_events() {
            use super::super::run;
            use super::super::test_support::{fixture_edit, invoke};
            use crate::checkout::test_support::{Fixture, with_silent_watch_on_marker};
            use crate::checkout::{CheckoutError, CheckoutFailure};
            use notify::event::{DataChange, ModifyKind};
            use notify::{Event, EventKind};
            use std::slice;

            let foreign_fixture = Fixture::create();
            foreign_fixture.write("input", b"original");
            foreign_fixture.write("other.rs", b"pub fn other() {}\n");
            let foreign_target = foreign_fixture.paths.root.join("other.rs");
            with_silent_watch_on_marker(
                &foreign_fixture,
                &[],
                move |marker_index, _marker, sender| {
                    // Markers: #1 pre-spawn, #2 prepare, #3-#4 applied double-fence, #5 post-exit.
                    if marker_index == 5 {
                        let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                            ModifyKind::Data(DataChange::Content),
                        ))
                        .add_path(foreign_target.clone())));
                    }
                },
                |snapshot, _send| {
                    let edit = fixture_edit("active-foreign", "input", 0, 8, "original", "mutated");
                    let mut cmd = invoke("exit-active");
                    cmd.current_dir(&foreign_fixture.paths.root)
                        .env("RTI_TEST_MUTANT", "active-foreign");
                    let err = run(snapshot, &mut cmd, slice::from_ref(&edit)).expect_err(
                        "foreign event at post-exit active boundary must fail Superseded",
                    );
                    assert!(matches!(
                        err,
                        CheckoutError::Failure(CheckoutFailure::Superseded(_))
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                },
            );

            let active_fixture = Fixture::create();
            active_fixture.write("input", b"original");
            active_fixture.write("other.rs", b"pub fn other() {}\n");
            let active_target = active_fixture.paths.root.join("input");
            with_silent_watch_on_marker(
                &active_fixture,
                &[],
                move |marker_index, _marker, sender| {
                    if marker_index == 5 {
                        let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                            ModifyKind::Data(DataChange::Content),
                        ))
                        .add_path(active_target.clone())));
                    }
                },
                |snapshot, _send| {
                    let edit = fixture_edit("active-self", "input", 0, 8, "original", "mutated");
                    let mut cmd = invoke("exit-active");
                    cmd.current_dir(&active_fixture.paths.root)
                        .env("RTI_TEST_MUTANT", "active-self");
                    let err = run(snapshot, &mut cmd, slice::from_ref(&edit)).expect_err(
                        "delayed event on active mutated file must preserve incomplete active",
                    );
                    assert!(matches!(
                        err,
                        CheckoutError::CampaignIncompleteActive {
                            id,
                            pending: 0,
                            status,
                            stderr,
                        } if id.as_inner() == "active-self"
                            && !status.is_empty()
                            && stderr.is_empty()
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Incomplete(_)))
                    ));
                },
            );
        }
    }

    mod recovery_lock {
        mod drop {
            #![expect(clippy::expect_used, reason = "fixture lock file setup must succeed")]
            use super::super::super::RecoveryLock;
            use std::fs::OpenOptions;

            #[test]
            fn unlocks_file_descriptor_when_dropped_even_with_cloned_handle() {
                let dir = tempfile::tempdir().expect("tempdir");
                let lock_path = dir.path().join("in-place.lock");
                let file = OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(&lock_path)
                    .expect("open lock");
                file.try_lock().expect("acquire lock");
                let inherited = file.try_clone().expect("clone fd");
                let guard = RecoveryLock(file);
                let probe = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&lock_path)
                    .expect("open probe");
                let _blocked = probe.try_lock().expect_err("held lock blocks probe");
                drop(guard);
                probe.try_lock().expect("drop unlocks even with cloned fd");
                drop((probe, inherited));
            }
        }
    }

    mod run_with_timeout {
        #![expect(
            clippy::expect_used,
            reason = "supervised timeout fixture must initialize cleanly"
        )]
        use super::super::{TimedOutput, TimeoutBudget, run_with_timeout};
        use crate::checkout::test_support::{
            Fixture, checkout, with_silent_watch, with_silent_watch_on_marker,
        };
        use crate::checkout::{CheckoutError, CheckoutFailure};
        use notify::event::{DataChange, ModifyKind};
        use notify::{Event, EventKind};
        use std::fs::{self, OpenOptions};
        use std::io::ErrorKind;
        use std::io::Write as _;
        use std::os::unix::fs::symlink;
        use std::path::PathBuf;
        use std::process::Command;
        use std::slice;
        use std::thread;
        use std::time::{Duration, Instant};

        #[test]
        fn captures_stdout_under_checkout_supervision() {
            let fixture = Fixture::create();
            let snapshot = checkout(&fixture);
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "printf supervised-ok"]);
            let outcome = run_with_timeout(
                &snapshot,
                &mut cmd,
                TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
            )
            .expect("supervised run");
            assert!(matches!(
                outcome,
                TimedOutput::Exited(output)
                    if output.status.success() && output.stdout == b"supervised-ok"
            ));
        }

        #[test]
        fn terminates_on_idle_timeout_under_supervision() {
            let fixture = Fixture::create();
            let snapshot = checkout(&fixture);
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "sleep 0.6"]);
            let outcome = run_with_timeout(
                &snapshot,
                &mut cmd,
                TimeoutBudget::try_new(80, 5_000).expect("valid budget"),
            )
            .expect("idle timeout");
            assert!(matches!(
                outcome,
                TimedOutput::TimedOut(output) if output.stdout.is_empty()
            ));
        }

        #[test]
        fn detects_source_tampering_during_supervised_timeout_run() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            let snapshot = checkout(&fixture);
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "printf 'altered' > \"$1\"", "_"])
                .arg(fixture.paths.root.join("src/lib.rs"));
            let outcome = run_with_timeout(
                &snapshot,
                &mut cmd,
                TimeoutBudget::try_new(12_000, 12_000).expect("valid budget"),
            );
            let unexpected = match outcome {
                Err(CheckoutError::Failure(CheckoutFailure::Superseded(_))) => None,
                Ok(TimedOutput::Exited(out)) => Some(format!("Exited({out:?})")),
                Ok(TimedOutput::TimedOut(out)) => Some(format!("TimedOut({out:?})")),
                Err(other) => Some(format!("Err({other:?})")),
            };
            assert_eq!(unexpected, None, "expected Superseded tampering error");
            assert!(matches!(
                snapshot.check(),
                Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
            ));
        }

        #[test]
        fn covers_timeouts_progress_and_spawn_without_os_events() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            with_silent_watch(&fixture, &[], |snapshot, _send| {
                // Spawn failure propagates Io(NotFound).
                let mut missing = Command::new("/nonexistent-rti-supervised-binary");
                let spawn_err = run_with_timeout(
                    snapshot,
                    &mut missing,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                )
                .err()
                .expect("missing executable must fail");
                assert!(matches!(
                    spawn_err,
                    CheckoutError::Io(err) if err.kind() == ErrorKind::NotFound
                ));

                // Steady periodic output (~360ms total > 250ms idle) requires idle renewal to exit cleanly.
                let mut steady = Command::new("/bin/sh");
                steady.args([
                    "-c",
                    "i=0; while [ \"$i\" -lt 12 ]; do printf a; sleep 0.03; i=$((i + 1)); done",
                ]);
                let steady_out = run_with_timeout(
                    snapshot,
                    &mut steady,
                    TimeoutBudget::try_new(250, 5_000).expect("valid budget"),
                )
                .expect("steady periodic output must not time out");
                assert!(matches!(
                    steady_out,
                    TimedOutput::Exited(output)
                        if output.status.success() && output.stdout == b"aaaaaaaaaaaa"
                ));

                // Hard timeout fires despite periodic output.
                let mut noisy = Command::new("/bin/sh");
                noisy.args([
                    "-c",
                    "i=0; while [ \"$i\" -lt 200 ]; do printf x; sleep 0.02; i=$((i + 1)); done",
                ]);
                let hard_out = run_with_timeout(
                    snapshot,
                    &mut noisy,
                    TimeoutBudget::try_new(250, 250).expect("valid budget"),
                )
                .expect("hard timeout returns TimedOut");
                assert!(matches!(
                    hard_out,
                    TimedOutput::TimedOut(output) if !output.stdout.is_empty()
                ));

                // Non-tampered idle-timeout control distinguishes TimedOut from Exited,
                // verifies idle fires before hard, and confirms graceful SIGTERM delivery.
                let mut idle_ctrl = Command::new("/bin/sh");
                idle_ctrl.args([
                    "-c",
                    "trap 'printf term-caught; exit 0' TERM; printf 'written\\n'; sleep 30 & wait",
                ]);
                let idle_started = Instant::now();
                let idle_out = run_with_timeout(
                    snapshot,
                    &mut idle_ctrl,
                    TimeoutBudget::try_new(500, 5_000).expect("valid budget"),
                )
                .expect("idle timeout control returns TimedOut");
                assert!(
                    idle_started.elapsed() < Duration::from_secs(3),
                    "idle timeout must fire well before the hard deadline",
                );
                assert!(matches!(
                    idle_out,
                    TimedOutput::TimedOut(output) if output.stdout == b"written\nterm-caught"
                ));
            });
        }

        #[test]
        fn cancels_running_child_on_midflight_watch_event_without_os_events() {
            let cancel_fixture = Fixture::create();
            cancel_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            let watched_path = cancel_fixture.paths.root.join("src/lib.rs");
            fs::create_dir_all(cancel_fixture.paths.root.join("target")).expect("target dir");
            let ready_file = cancel_fixture.paths.root.join("target/cancel-ready");
            with_silent_watch(&cancel_fixture, &[], |snapshot, send| {
                let sender = send.clone();
                let target = watched_path.clone();
                let ready = ready_file.clone();
                let started = Instant::now();
                let err = thread::scope(|scope| {
                    let injector = scope.spawn(move || {
                        let wait_start = Instant::now();
                        while !ready.exists() && wait_start.elapsed() < Duration::from_secs(4) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                            ModifyKind::Data(DataChange::Content),
                        ))
                        .add_path(target)));
                    });
                    let mut sleeper = Command::new("/bin/sh");
                    sleeper
                        .args(["-c", "touch \"$1\" && exec sleep 30", "_"])
                        .arg(&ready_file);
                    let outcome = run_with_timeout(
                        snapshot,
                        &mut sleeper,
                        TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                    );
                    injector.join().expect("injector finished");
                    outcome
                })
                .err()
                .expect("mid-flight event must cancel child");
                assert!(
                    started.elapsed() < Duration::from_secs(3),
                    "mid-flight cancellation must stop child well before timeout",
                );
                assert!(matches!(
                    err,
                    CheckoutError::Failure(CheckoutFailure::Superseded(_))
                ));
                let mut follow_up = Command::new("/bin/sh");
                follow_up.args(["-c", "printf skipped"]);
                assert!(matches!(
                    run_with_timeout(
                        snapshot,
                        &mut follow_up,
                        TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                    ),
                    Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                ));
            });
        }

        #[test]
        fn detects_pre_timeout_edit_and_file_swap_without_os_events() {
            // Pre-timeout edit with generous idle margin: write, print marker, then sleep 30s -> TimedOut -> Superseded.
            let timeout_fixture = Fixture::create();
            timeout_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            let timeout_target = timeout_fixture.paths.root.join("src/lib.rs");
            with_silent_watch(&timeout_fixture, &[], |snapshot, _send| {
                let mut cmd = Command::new("/bin/sh");
                cmd.args([
                    "-c",
                    "printf 'altered' > \"$1\" && printf 'written\\n' && exec sleep 30",
                    "_",
                ])
                .arg(&timeout_target);
                let err = run_with_timeout(
                    snapshot,
                    &mut cmd,
                    TimeoutBudget::try_new(500, 5_000).expect("valid budget"),
                )
                .err()
                .expect("pre-timeout tamper must fail Superseded");
                assert_eq!(
                    fs::read(&timeout_target).expect("read tampered"),
                    b"altered"
                );
                assert!(matches!(
                    err,
                    CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                        if detail.contains("src/lib.rs")
                ));
                assert!(matches!(
                    snapshot.check(),
                    Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                ));
            });

            // Immediate content edit, deletion, file swap, and equal-target symlink swap.
            let swap_fixture = Fixture::create();
            swap_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            with_silent_watch(&swap_fixture, &[], |snapshot, _send| {
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "cp \"$1\" \"$2\" && mv \"$2\" \"$1\"", "_"])
                    .arg(swap_fixture.paths.root.join("src/lib.rs"))
                    .arg(swap_fixture.paths.root.join("target/replaced.rs"));
                let err = run_with_timeout(
                    snapshot,
                    &mut cmd,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                )
                .err()
                .expect("same-byte file swap must fail");
                assert!(matches!(
                    err,
                    CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                        if detail.contains("captured file identity")
                ));
                assert!(matches!(
                    snapshot.check(),
                    Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                ));
            });
        }

        #[test]
        fn detects_symlink_swap_and_source_deletion_without_os_events() {
            let link_fixture = Fixture::create();
            link_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            let link_path = link_fixture.paths.root.join("src/link.rs");
            symlink("lib.rs", &link_path).expect("create symlink");
            with_silent_watch(&link_fixture, &[], |snapshot, _send| {
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "ln -s lib.rs \"$2\" && mv \"$2\" \"$1\"", "_"])
                    .arg(&link_path)
                    .arg(link_fixture.paths.root.join("target/link_swap.rs"));
                let err = run_with_timeout(
                    snapshot,
                    &mut cmd,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                )
                .err()
                .expect("equal-target symlink swap must fail");
                assert!(matches!(
                    err,
                    CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                        if detail.contains("captured file identity")
                ));
                assert!(matches!(
                    snapshot.check(),
                    Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                ));
            });

            let del_fixture = Fixture::create();
            del_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            with_silent_watch(&del_fixture, &[], |snapshot, _send| {
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "rm \"$1\"", "_"])
                    .arg(del_fixture.paths.root.join("src/lib.rs"));
                let err = run_with_timeout(
                    snapshot,
                    &mut cmd,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                )
                .err()
                .expect("deleted source file must fail");
                assert!(matches!(
                    err,
                    CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                        if detail.contains("src/lib.rs")
                ));
                assert!(matches!(
                    snapshot.check(),
                    Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                ));
            });
        }

        #[test]
        fn enforces_seed_policy_under_supervised_timeout_without_os_events() {
            // All four seed cases under run_with_timeout.
            let seed_fixture = Fixture::create();
            seed_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            let existing_seed = PathBuf::from("proptest-regressions/existing.txt");
            let new_seed = PathBuf::from("proptest-regressions/new.txt");
            seed_fixture.write("proptest-regressions/existing.txt", b"cc 1111\n");
            with_silent_watch(
                &seed_fixture,
                &[existing_seed.clone(), new_seed.clone()],
                |snapshot, _send| {
                    let mut create_seed = Command::new("/bin/sh");
                    create_seed
                        .args(["-c", "printf 'cc 2222\\n' > \"$1\"", "_"])
                        .arg(seed_fixture.paths.root.join(&new_seed));
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut create_seed,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        )
                        .expect("creating new seed must succeed"),
                        TimedOutput::Exited(output) if output.status.success()
                    ));

                    let mut append_seed = Command::new("/bin/sh");
                    append_seed
                        .args(["-c", "printf 'cc 3333\\n' >> \"$1\"", "_"])
                        .arg(seed_fixture.paths.root.join(&existing_seed));
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut append_seed,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        )
                        .expect("in-place seed append must succeed"),
                        TimedOutput::Exited(output) if output.status.success()
                    ));

                    let mut swap_seed = Command::new("/bin/sh");
                    swap_seed
                        .args(["-c", "cp \"$1\" \"$2\" && mv \"$2\" \"$1\"", "_"])
                        .arg(seed_fixture.paths.root.join(&existing_seed))
                        .arg(seed_fixture.paths.root.join("target/seed_swap.txt"));
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut swap_seed,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        ),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains("captured file identity")
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                },
            );
        }

        #[test]
        fn drains_trailing_boundary_and_rejects_seed_truncation_without_os_events() {
            // Trailing boundary pin on unchanged tree (marker #2 is the post-run fence).
            let trail_fixture = Fixture::create();
            trail_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            let trail_target = trail_fixture.paths.root.join("src/lib.rs");
            with_silent_watch_on_marker(
                &trail_fixture,
                &[],
                move |marker_index, _marker, sender| {
                    if marker_index == 2 {
                        let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                            ModifyKind::Data(DataChange::Content),
                        ))
                        .add_path(trail_target.clone())));
                    }
                },
                |snapshot, _send| {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", "printf clean"]);
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut cmd,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        ),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                },
            );

            // Pre-existing seed truncation fails Superseded.
            let trunc_fixture = Fixture::create();
            trunc_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
            let trunc_seed = PathBuf::from("proptest-regressions/existing.txt");
            trunc_fixture.write("proptest-regressions/existing.txt", b"cc 1111\n");
            with_silent_watch(
                &trunc_fixture,
                slice::from_ref(&trunc_seed),
                |snapshot, _send| {
                    let existing_path = trunc_fixture.paths.root.join(&trunc_seed);
                    OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&existing_path)
                        .expect("truncate seed")
                        .write_all(b"")
                        .expect("clear seed");
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", "printf done"]);
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut cmd,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        ),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains("existing.txt")
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                },
            );
        }

        #[test]
        fn distinguishes_real_leader_echild_from_non_echild_poll_errors() {
            use super::super::{exited, run_with_timeout_with_poll};
            use rustix::io::Errno;
            use rustix::process::{Pid, WaitOptions, test_kill_process, waitpid};
            use std::thread;
            use std::time::{Duration, Instant};

            const EXIT_OK: i32 = 0;

            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"pub fn ok() {}\n");

            // 1. Real kernel ECHILD after external reaping classifies as LostOwnership.
            with_silent_watch(&fixture, &[], |snapshot, _send| {
                let mut fast = Command::new("/bin/sh");
                fast.args(["-c", "exit 0"]);
                let mut reaped_once = false;
                let err = run_with_timeout_with_poll(
                    snapshot,
                    &mut fast,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                    |child| {
                        if !reaped_once {
                            reaped_once = true;
                            let pid =
                                Pid::from_raw(i32::try_from(child.id()).expect("pid fits i32"))
                                    .expect("positive pid");
                            let (_reaped_pid, status) = waitpid(Some(pid), WaitOptions::empty())
                                .expect("reap leader externally")
                                .expect("leader exited");
                            assert_eq!(status.exit_status(), Some(EXIT_OK));
                        }
                        // Now `exited(child)` calls kernel `waitid` on an already-reaped PID -> ECHILD.
                        exited(child)
                    },
                )
                .err()
                .expect("real kernel ECHILD must propagate");
                assert!(matches!(err, CheckoutError::Errno(Errno::CHILD)));
            });

            // 2. Non-ECHILD poll error stops and reaps the live child before returning.
            with_silent_watch(&fixture, &[], |snapshot, _send| {
                let ready = fixture.paths.root.join("target/poll-err-ready");
                let mut live = Command::new("/bin/sh");
                live.args(["-c", "sleep 30 & : > \"$1\"; wait", "_"])
                    .arg(&ready);
                let mut live_pid_raw = None;
                let err = run_with_timeout_with_poll(
                    snapshot,
                    &mut live,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                    |child| {
                        let wait = Instant::now();
                        while !ready.exists() && wait.elapsed() < Duration::from_secs(4) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        live_pid_raw = Some(child.id());
                        Err(CheckoutError::Errno(Errno::INVAL))
                    },
                )
                .err()
                .expect("non-ECHILD poll error must propagate");
                assert!(matches!(err, CheckoutError::Errno(Errno::INVAL)));
                let live_pid = Pid::from_raw(
                    i32::try_from(live_pid_raw.expect("saw child")).expect("pid fits i32"),
                )
                .expect("positive pid");
                assert_eq!(test_kill_process(live_pid), Err(Errno::SRCH));
            });
        }
    }

    mod run_bounded {
        #![expect(
            clippy::expect_used,
            reason = "bounded shell fixtures must execute cleanly"
        )]
        use super::super::{CheckoutError, TimedOutput, TimeoutBudget, run_bounded};
        use std::io::ErrorKind;
        use std::process::Command;
        use std::time::{Duration, Instant};

        #[test]
        fn captures_output_on_normal_exit() {
            const EXPECTED_CODE: i32 = 7;

            let mut fast = Command::new("/bin/sh");
            fast.env("RTI_PARENT_EVIDENCE", "should-be-stripped")
                .args(["-c", "printf 'bounded-ok:%s' \"$RTI_PARENT_EVIDENCE\""]);
            let exited = run_bounded(
                &mut fast,
                TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
            )
            .expect("fast command succeeds");
            assert!(matches!(
                exited,
                TimedOutput::Exited(output)
                    if output.status.success() && output.stdout == b"bounded-ok:"
            ));

            let mut failing = Command::new("/bin/sh");
            failing.args(["-c", "printf err-detail >&2; exit 7"]);
            let failed = run_bounded(
                &mut failing,
                TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
            )
            .expect("nonzero command exits cleanly");
            assert!(matches!(
                failed,
                TimedOutput::Exited(output)
                    if output.status.code() == Some(EXPECTED_CODE) && output.stderr == b"err-detail"
            ));

            let mut missing = Command::new("/nonexistent-rti-bounded-binary");
            let spawn_outcome = run_bounded(
                &mut missing,
                TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
            );
            assert!(matches!(
                spawn_outcome,
                Err(CheckoutError::Io(io_err)) if io_err.kind() == ErrorKind::NotFound
            ));
        }

        #[test]
        fn terminates_on_idle_timeout_before_hard_deadline() {
            let mut silent = Command::new("/bin/sh");
            // Emit readiness line after installing trap so idle_deadline starts once trap is armed.
            silent.args([
                "-c",
                "trap 'printf term-caught; exit 0' TERM; sleep 30 & printf 'armed\\n'; wait",
            ]);
            let started = Instant::now();
            let timed_out = run_bounded(
                &mut silent,
                TimeoutBudget::try_new(450, 5_000).expect("valid budget"),
            )
            .expect("idle timeout returns TimedOut");
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "idle timeout must fire well before the hard deadline",
            );
            assert!(matches!(
                timed_out,
                TimedOutput::TimedOut(output) if output.stdout == b"armed\nterm-caught"
            ));
        }

        #[test]
        fn terminates_on_hard_timeout_despite_periodic_output() {
            let mut noisy = Command::new("/bin/sh");
            noisy.args([
                "-c",
                "i=0; while [ \"$i\" -lt 200 ]; do printf x; sleep 0.02; i=$((i + 1)); done",
            ]);
            let timed_out = run_bounded(
                &mut noisy,
                TimeoutBudget::try_new(1_000, 1_000).expect("valid budget"),
            )
            .expect("hard timeout returns TimedOut");
            assert!(matches!(
                timed_out,
                TimedOutput::TimedOut(output) if !output.stdout.is_empty()
            ));
        }

        #[test]
        fn renews_idle_deadline_on_periodic_output_until_clean_exit() {
            let mut steady = Command::new("/bin/sh");
            steady.args([
                "-c",
                "i=0; while [ \"$i\" -lt 5 ]; do printf a; sleep 0.04; i=$((i + 1)); done",
            ]);
            let exited = run_bounded(
                &mut steady,
                TimeoutBudget::try_new(120, 5_000).expect("valid budget"),
            )
            .expect("steady periodic output must not hit idle timeout");
            assert!(matches!(
                exited,
                TimedOutput::Exited(output)
                    if output.status.success() && output.stdout == b"aaaaa"
            ));
        }

        #[test]
        fn returns_interrupted_when_signal_latched() {
            use std::env;

            const PROBE: &str = "checkout::campaign::test_support::assert_run_bounded_returns_interrupted_on_sigterm";
            let out = Command::new(env::current_exe().expect("test binary"))
                .args(["--exact", PROBE, "--ignored"])
                .output()
                .expect("run interrupted probe");
            assert!(
                out.status.success(),
                "interrupted probe failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        }

        #[test]
        fn stops_and_reaps_live_child_on_poll_error() {
            use super::super::run_bounded_with_poll;
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::fs;
            use std::io;
            use std::thread;

            let dir = tempfile::tempdir().expect("tempdir");
            for use_io in [false, true] {
                let ready = dir.path().join(format!("ready-{use_io}"));
                let marker = dir.path().join(format!("term-{use_io}"));
                let mut live_cmd = Command::new("/bin/sh");
                live_cmd
                    .args([
                        "-c",
                        "trap 'printf term > \"$2\"; exit 0' TERM; sleep 30 & : > \"$1\"; wait",
                        "_",
                    ])
                    .arg(&ready)
                    .arg(&marker);
                let mut recorded_pid = None;
                let poll_err = run_bounded_with_poll(
                    &mut live_cmd,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                    |child| {
                        let started = Instant::now();
                        while !ready.exists() && started.elapsed() < Duration::from_secs(4) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        assert!(ready.exists(), "child armed SIGTERM trap");
                        recorded_pid = Some(child.id());
                        if use_io {
                            Err(CheckoutError::Io(io::Error::other("poll-io")))
                        } else {
                            Err(CheckoutError::Errno(Errno::INVAL))
                        }
                    },
                )
                .err()
                .expect("injected poll error must propagate");
                if use_io {
                    assert!(matches!(
                        &poll_err,
                        CheckoutError::Io(io_err) if io_err.to_string() == "poll-io"
                    ));
                } else {
                    assert!(matches!(poll_err, CheckoutError::Errno(Errno::INVAL)));
                }
                let live_pid = Pid::from_raw(
                    i32::try_from(recorded_pid.expect("poll saw child")).expect("pid fits i32"),
                )
                .expect("positive pid");
                assert_eq!(test_kill_process(live_pid), Err(Errno::SRCH));
                assert_eq!(fs::read(&marker).expect("stop sent SIGTERM"), b"term");
            }
        }

        #[test]
        fn skips_signaling_unowned_pid_on_echild_poll_error() {
            use super::super::run_bounded_with_poll;
            use rustix::io::Errno;
            use rustix::process::{Pid, WaitOptions, waitpid};
            use std::io;
            use std::thread;

            const EXIT_OK: i32 = 0;

            let dir = tempfile::tempdir().expect("tempdir");
            for use_io in [false, true] {
                let echild_ready = dir.path().join(format!("echild-ready-{use_io}"));
                let echild_marker = dir.path().join(format!("echild-term-{use_io}"));
                let mut echild_cmd = Command::new("/bin/sh");
                echild_cmd
                    .args([
                        "-c",
                        "trap 'printf term > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.1",
                        "_",
                    ])
                    .arg(&echild_ready)
                    .arg(&echild_marker);
                let mut echild_pid = None;
                let echild_err = run_bounded_with_poll(
                    &mut echild_cmd,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                    |child| {
                        let started = Instant::now();
                        while !echild_ready.exists() && started.elapsed() < Duration::from_secs(4) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        assert!(echild_ready.exists(), "echild fixture armed trap");
                        echild_pid = Some(child.id());
                        if use_io {
                            Err(CheckoutError::Io(io::Error::from_raw_os_error(
                                Errno::CHILD.raw_os_error(),
                            )))
                        } else {
                            Err(CheckoutError::Errno(Errno::CHILD))
                        }
                    },
                )
                .err()
                .expect("ECHILD must propagate");
                if use_io {
                    assert!(matches!(
                        &echild_err,
                        CheckoutError::Io(io_err)
                            if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                    ));
                } else {
                    assert!(matches!(echild_err, CheckoutError::Errno(Errno::CHILD)));
                }
                let unowned_pid = Pid::from_raw(
                    i32::try_from(echild_pid.expect("poll saw echild")).expect("pid fits i32"),
                )
                .expect("positive pid");
                let (_reaped_pid, status) = waitpid(Some(unowned_pid), WaitOptions::empty())
                    .expect("waitpid reaps un-signaled test fixture")
                    .expect("child exited cleanly");
                assert_eq!(status.exit_status(), Some(EXIT_OK));
                assert!(!echild_marker.exists(), "ECHILD must not send SIGTERM");
            }
        }

        #[test]
        fn stop_with_poll_propagates_echild_lost_ownership() {
            use super::super::{StopOutcome, stop_with_poll};
            use rustix::io::Errno;
            use std::fs;
            use std::os::unix::process::CommandExt as _;
            use std::thread;

            const EXIT_OK: i32 = 0;

            let dir = tempfile::tempdir().expect("tempdir");

            // Entry ECHILD returns LostOwnership without sending SIGTERM.
            let entry_ready = dir.path().join("entry-ready");
            let entry_marker = dir.path().join("entry-term");
            let mut entry_cmd = Command::new("/bin/sh");
            entry_cmd
                .args([
                    "-c",
                    "trap 'printf term > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.12",
                    "_",
                ])
                .arg(&entry_ready)
                .arg(&entry_marker)
                .process_group(0);
            let mut entry_child = entry_cmd.spawn().expect("spawn entry echild");
            let wait_entry = Instant::now();
            while !entry_ready.exists() && wait_entry.elapsed() < Duration::from_secs(4) {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(entry_ready.exists());
            assert_eq!(
                stop_with_poll(&entry_child, Duration::from_secs(5), |_| {
                    Err(CheckoutError::Errno(Errno::CHILD))
                }),
                StopOutcome::LostOwnership
            );
            let entry_status = entry_child.wait().expect("reap entry child");
            assert_eq!(entry_status.code(), Some(EXIT_OK));
            assert!(!entry_marker.exists());

            // Mid-grace ECHILD sends SIGTERM then returns LostOwnership without waiting out grace.
            let mid_ready = dir.path().join("mid-ready");
            let mid_marker = dir.path().join("mid-term");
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
            assert!(mid_ready.exists());
            let mut first_call = true;
            let mid_started = Instant::now();
            assert_eq!(
                stop_with_poll(&mid_child, Duration::from_secs(5), |_| {
                    if first_call {
                        first_call = false;
                        Ok(false)
                    } else {
                        Err(CheckoutError::Errno(Errno::CHILD))
                    }
                }),
                StopOutcome::LostOwnership
            );
            assert!(mid_started.elapsed() < Duration::from_secs(2));
            let mid_status = mid_child.wait().expect("reap mid-grace child");
            assert_eq!(mid_status.code(), Some(EXIT_OK));
            assert_eq!(
                fs::read(&mid_marker).expect("SIGTERM reached child"),
                b"term"
            );

            // Grace-end ECHILD (observed on the final check right before SIGKILL) returns LostOwnership.
            let end_ready = dir.path().join("end-ready");
            let mut end_cmd = Command::new("/bin/sh");
            end_cmd
                .args(["-c", "trap '' TERM; : > \"$1\"; sleep 0.12", "_"])
                .arg(&end_ready)
                .process_group(0);
            let mut end_child = end_cmd.spawn().expect("spawn grace-end echild");
            let wait_end = Instant::now();
            while !end_ready.exists() && wait_end.elapsed() < Duration::from_secs(4) {
                thread::sleep(Duration::from_millis(5));
            }
            let grace = Duration::from_millis(40);
            let grace_started = Instant::now();
            assert_eq!(
                stop_with_poll(&end_child, grace, |_| {
                    if grace_started.elapsed() < grace {
                        Ok(false)
                    } else {
                        Err(CheckoutError::Errno(Errno::CHILD))
                    }
                }),
                StopOutcome::LostOwnership
            );
            let end_status = end_child.wait().expect("reap grace-end child");
            assert_eq!(end_status.code(), Some(EXIT_OK));
        }

        #[test]
        fn stop_with_poll_preserves_grace_for_isolated_descendant_on_poll_errors() {
            use super::super::{StopOutcome, reap, stop_with_poll};
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::env;
            use std::fs;
            use std::os::unix::process::CommandExt as _;
            use std::process::Stdio;
            use std::thread;

            const LEADER_PROBE: &str = "checkout::campaign::test_support::assert_leader_forwards_sigterm_to_isolated_descendant";

            let dir = tempfile::tempdir().expect("tempdir");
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
                let outcome = stop_with_poll(&leader, Duration::from_millis(450), |_| {
                    if !entry_err && first {
                        first = false;
                        Ok(false)
                    } else {
                        Err(CheckoutError::Errno(Errno::INVAL))
                    }
                });
                let status = reap(&mut leader).expect("reap leader");
                assert_eq!(outcome, StopOutcome::Owned);
                assert!(
                    status.success(),
                    "leader must exit cleanly after forwarding"
                );
                assert_eq!(
                    fs::read(&forwarded).expect("forwarded marker"),
                    b"forwarded"
                );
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
        }

        #[test]
        fn stop_with_poll_and_finish_supervised_child_handle_owned_and_lost_paths() {
            use super::super::{
                StopOutcome, SupervisionOutcome, finish_supervised_child, stop_with_poll,
            };
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::io;
            use std::os::unix::process::CommandExt as _;

            const EXIT_OK: i32 = 0;

            let mut short_cmd = Command::new("/bin/sh");
            short_cmd.args(["-c", "exit 0"]).process_group(0);
            let mut short_child = short_cmd.spawn().expect("spawn short");
            assert_eq!(
                stop_with_poll(&short_child, Duration::from_millis(40), |_| Ok(true)),
                StopOutcome::Owned
            );
            let mut first_ok = true;
            assert_eq!(
                stop_with_poll(&short_child, Duration::from_secs(5), |_| {
                    if first_ok {
                        first_ok = false;
                        Ok(false)
                    } else {
                        Ok(true)
                    }
                }),
                StopOutcome::Owned
            );
            assert_eq!(
                stop_with_poll(&short_child, Duration::from_millis(30), |_| Ok(false)),
                StopOutcome::Owned
            );
            let _reaped = short_child.wait().expect("reap short");

            // finish_supervised_child skips reap on StopOutcome::LostOwnership (both Ok and Err primary).
            for with_primary_err in [false, true] {
                let mut live = Command::new("/bin/sh");
                live.args(["-c", "sleep 0.08"]).process_group(0);
                let mut live_child = live.spawn().expect("spawn unowned live child");
                let supervised = if with_primary_err {
                    SupervisionOutcome::NeedsStop(Err(CheckoutError::Interrupted))
                } else {
                    SupervisionOutcome::NeedsStop(Ok(()))
                };
                let res = finish_supervised_child(&mut live_child, supervised, |_| {
                    StopOutcome::LostOwnership
                });
                if with_primary_err {
                    assert!(matches!(
                        res,
                        Err(CheckoutError::ProcessCleanupFailed { err, cleanup })
                            if matches!(*err, CheckoutError::Interrupted)
                                && matches!(*cleanup, CheckoutError::Errno(Errno::CHILD))
                    ));
                } else {
                    assert!(matches!(res, Err(CheckoutError::Errno(Errno::CHILD))));
                }
                let clean_status = live_child
                    .wait()
                    .expect("child was NOT reaped or SIGKILLed");
                assert_eq!(clean_status.code(), Some(EXIT_OK));
            }

            // Unrelated Io(ECHILD) inside NeedsStop (e.g. from a lifecycle git helper) MUST still
            // stop and reap a live runner rather than inferring leader ownership loss.
            let mut runner = Command::new("/bin/sh");
            runner.args(["-c", "sleep 30"]).process_group(0);
            let mut runner_child = runner.spawn().expect("spawn live runner");
            let runner_pid = Pid::from_raw(i32::try_from(runner_child.id()).expect("pid"))
                .expect("positive pid");
            let mut stop_ran = false;
            let unrelated_err = finish_supervised_child(
                &mut runner_child,
                SupervisionOutcome::<()>::NeedsStop(Err(CheckoutError::Io(
                    io::Error::from_raw_os_error(Errno::CHILD.raw_os_error()),
                ))),
                |_| {
                    stop_ran = true;
                    StopOutcome::Owned
                },
            )
            .expect_err("unrelated Io(ECHILD) must propagate");
            assert!(
                stop_ran,
                "unrelated Io(ECHILD) must still stop the live runner"
            );
            assert_eq!(test_kill_process(runner_pid), Err(Errno::SRCH));
            assert!(matches!(
                &unrelated_err,
                CheckoutError::Io(io_err)
                    if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
            ));
        }

        #[test]
        fn finish_supervised_child_reaps_exited_without_stopping() {
            use super::super::{StopOutcome, SupervisionOutcome, exited, finish_supervised_child};
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::os::unix::process::CommandExt as _;
            use std::thread;

            const SAMPLE_VAL: u8 = 42;

            let mut fast = Command::new("/bin/sh");
            fast.args(["-c", "exit 0"]).process_group(0);
            let mut fast_child = fast.spawn().expect("spawn fast");
            let wait_fast = Instant::now();
            while !exited(&fast_child).expect("poll fast child")
                && wait_fast.elapsed() < Duration::from_secs(4)
            {
                thread::sleep(Duration::from_millis(5));
            }
            let fast_pid =
                Pid::from_raw(i32::try_from(fast_child.id()).expect("pid")).expect("positive pid");
            let mut stop_called = false;
            let (val, fast_status) = finish_supervised_child(
                &mut fast_child,
                SupervisionOutcome::Exited(SAMPLE_VAL),
                |_| {
                    stop_called = true;
                    StopOutcome::Owned
                },
            )
            .expect("Exited reaps cleanly");
            assert!(!stop_called);
            assert_eq!(val, SAMPLE_VAL);
            assert!(fast_status.success());
            assert_eq!(test_kill_process(fast_pid), Err(Errno::SRCH));
        }
    }

    /// Evidence for `TimeoutBudget`.
    mod timeout_budget {
        mod from_scaled_secs {
            use super::super::super::{Duration, TimeoutBudget};

            #[test]
            fn clamps_zero_scales_and_caps_overflow() {
                let clamped_zero = TimeoutBudget::from_scaled_secs(0, 0, 10);
                assert_eq!(clamped_zero.idle(), Duration::from_secs(1));
                assert_eq!(clamped_zero.hard(), Duration::from_secs(1));

                let scaled = TimeoutBudget::from_scaled_secs(10, 4, 100);
                assert_eq!(scaled.idle(), Duration::from_secs(10));
                assert_eq!(scaled.hard(), Duration::from_secs(40));

                let capped = TimeoutBudget::from_scaled_secs(10, 20, 50);
                assert_eq!(capped.idle(), Duration::from_secs(10));
                assert_eq!(capped.hard(), Duration::from_secs(50));

                let low_cap = TimeoutBudget::from_scaled_secs(50, 2, 10);
                assert_eq!(low_cap.idle(), Duration::from_secs(50));
                assert_eq!(low_cap.hard(), Duration::from_secs(50));

                let product_overflow = TimeoutBudget::from_scaled_secs(2, u64::MAX, 3_600);
                assert_eq!(product_overflow.idle(), Duration::from_secs(2));
                assert_eq!(product_overflow.hard(), Duration::from_secs(3_600));

                let overflow = TimeoutBudget::from_scaled_secs(u64::MAX, 2, 50);
                assert_eq!(overflow.idle(), Duration::from_millis(u64::MAX));
                assert_eq!(overflow.hard(), Duration::from_millis(u64::MAX));
            }
        }

        mod hard {
            #![expect(
                clippy::expect_used,
                reason = "valid timeout budgets must construct cleanly"
            )]
            use super::super::super::{Duration, TimeoutBudget, TimeoutBudgetError};

            #[test]
            fn exposes_hard_duration_and_rejects_idle_exceeding_hard() {
                assert_eq!(
                    TimeoutBudget::try_new(11, 10).expect_err("idle exceeding hard must fail"),
                    TimeoutBudgetError::IdleExceedsHard
                );
                let ordered = TimeoutBudget::try_new(5, 20).expect("ordered positive bounds valid");
                assert_eq!(ordered.hard(), Duration::from_millis(20));
            }
        }

        mod idle {
            #![expect(
                clippy::expect_used,
                reason = "valid timeout budgets must construct cleanly"
            )]
            use super::super::super::{Duration, TimeoutBudget, TimeoutBudgetError};

            #[test]
            fn exposes_idle_duration_and_rejects_zero_idle() {
                assert_eq!(
                    TimeoutBudget::try_new(0, 0).expect_err("zero idle must fail"),
                    TimeoutBudgetError::ZeroIdle
                );
                assert_eq!(
                    TimeoutBudget::try_new(0, 10)
                        .expect_err("zero idle with positive hard must fail"),
                    TimeoutBudgetError::ZeroIdle
                );
                let equal = TimeoutBudget::try_new(5, 5).expect("equal positive bounds valid");
                assert_eq!(equal.idle(), Duration::from_millis(5));
            }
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

    /// Evidence for `combine_supervision_and_reap`.
    mod combine_supervision_and_reap {
        #![expect(
            clippy::expect_used,
            reason = "pure error-combination properties assert exact outcomes"
        )]
        use super::super::{CheckoutError, combine_supervision_and_reap};
        use crate::checkout::test_support::cases;
        use proptest::prelude::*;
        use std::io;
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::ExitStatus;

        const MIN_EXIT_CODE: i32 = 0;
        const MAX_EXIT_CODE: i32 = 125;

        proptest! {
            #![proptest_config(cases(64))]
            #[test]
            fn preserves_all_four_supervision_and_reap_combinations(
                outcome in "[a-z0-9]{1,12}",
                exit_code in MIN_EXIT_CODE..=MAX_EXIT_CODE,
                sup_msg in "sup_[a-z0-9]{1,12}",
                cleanup_msg in "reap_[a-z0-9]{1,12}",
            ) {
                let status = ExitStatus::from_raw(exit_code << 8);

                let (got_outcome, got_status) =
                    combine_supervision_and_reap(Ok(outcome.as_str()), Ok(status))
                        .expect("Ok+Ok must return both values");
                prop_assert_eq!(got_outcome, outcome.as_str());
                prop_assert_eq!(got_status, status);

                let only_cleanup = combine_supervision_and_reap(
                    Ok(outcome.as_str()),
                    Err(CheckoutError::Io(io::Error::other(cleanup_msg.clone()))),
                )
                .expect_err("Ok+Err must return cleanup error");
                prop_assert!(matches!(
                    &only_cleanup,
                    CheckoutError::Io(io_err) if io_err.to_string() == cleanup_msg
                ));

                let only_sup = combine_supervision_and_reap::<&str>(
                    Err(CheckoutError::Io(io::Error::other(sup_msg.clone()))),
                    Ok(status),
                )
                .expect_err("Err+Ok must return supervision error");
                prop_assert!(matches!(
                    &only_sup,
                    CheckoutError::Io(io_err) if io_err.to_string() == sup_msg
                ));

                let both = combine_supervision_and_reap::<&str>(
                    Err(CheckoutError::Io(io::Error::other(sup_msg.clone()))),
                    Err(CheckoutError::Io(io::Error::other(cleanup_msg.clone()))),
                )
                .expect_err("Err+Err must return ProcessCleanupFailed");
                let combined_ok = matches!(
                    &both,
                    CheckoutError::ProcessCleanupFailed { cleanup, err }
                        if matches!(cleanup.as_ref(), CheckoutError::Io(io_err) if io_err.to_string() == cleanup_msg)
                            && matches!(err.as_ref(), CheckoutError::Io(io_err) if io_err.to_string() == sup_msg)
                );
                prop_assert!(combined_ok);
            }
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
        #![expect(
            clippy::expect_used,
            reason = "generated fixture names and edits construct valid checkouts"
        )]
        use super::super::run;
        use super::super::test_support::{fixture_edit, invoke};
        use crate::checkout::test_support::{
            Fixture, cases, with_silent_watch, with_silent_watch_on_marker,
        };
        use crate::checkout::{CheckoutError, CheckoutFailure};
        use notify::event::{DataChange, ModifyKind};
        use notify::{Event, EventKind};
        use proptest::prelude::*;
        use std::process::Command;
        use std::slice;

        proptest! {
            #![proptest_config(cases(2))]
            #[test]
            fn preserves_its_contract(name in "[a-k]{1,9}") {
                super::super::test_support::protocol(&name);
            }

            #[test]
            fn attests_normal_and_between_edits_exits_without_os_events(
                stem in "[a-z]{2,8}",
                token in "[a-z0-9]{1,8}",
                mutant in "[a-k]{2,8}",
            ) {
                let rel = format!("src/{stem}.rs");
                let edited = format!("pub fn edited_{token}() {{}}\n");

                let clean_fixture = Fixture::create();
                clean_fixture.write(&rel, b"pub fn ok() {}\n");
                with_silent_watch(&clean_fixture, &[], |snapshot, _send| {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", "printf '%s' \"$1\"", "_", &token]);
                    let out = run(snapshot, &mut cmd, &[]).expect("clean run");
                    assert!(out.status.success());
                    assert_eq!(out.stdout, token.as_bytes());
                });

                let edit_fixture = Fixture::create();
                edit_fixture.write(&rel, b"pub fn ok() {}\n");
                with_silent_watch(&edit_fixture, &[], |snapshot, _send| {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", "printf '%s' \"$2\" > \"$1\"", "_"])
                        .arg(edit_fixture.paths.root.join(&rel))
                        .arg(&edited);
                    assert!(matches!(
                        run(snapshot, &mut cmd, &[]),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains(&rel)
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });

                let swap_fixture = Fixture::create();
                swap_fixture.write(&rel, b"pub fn ok() {}\n");
                with_silent_watch(&swap_fixture, &[], |snapshot, _send| {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", "cp \"$1\" \"$2\" && mv \"$2\" \"$1\"", "_"])
                        .arg(swap_fixture.paths.root.join(&rel))
                        .arg(swap_fixture.paths.root.join("target/replaced.rs"));
                    assert!(matches!(
                        run(snapshot, &mut cmd, &[]),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains("captured file identity")
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });

                let trail_fixture = Fixture::create();
                trail_fixture.write(&rel, b"pub fn ok() {}\n");
                let trail_target = trail_fixture.paths.root.join(&rel);
                with_silent_watch_on_marker(
                    &trail_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 2 {
                            let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                ModifyKind::Data(DataChange::Content),
                            ))
                            .add_path(trail_target.clone())));
                        }
                    },
                    |snapshot, _send| {
                        let mut cmd = Command::new("/bin/sh");
                        cmd.args(["-c", "printf clean"]);
                        assert!(matches!(
                            run(snapshot, &mut cmd, &[]),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    },
                );

                let pending_clean = Fixture::create();
                pending_clean.write("input", b"original");
                pending_clean.write(&rel, b"pub fn ok() {}\n");
                with_silent_watch(&pending_clean, &[], |snapshot, _send| {
                    let edit = fixture_edit(&mutant, "input", 0, 8, "original", "mutated");
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", "printf early"]);
                    assert!(matches!(
                        run(snapshot, &mut cmd, slice::from_ref(&edit)),
                        Err(CheckoutError::CampaignIncompleteBetweenEdits {
                            pending: 1,
                            status,
                            stderr,
                        }) if !status.is_empty() && stderr.is_empty()
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Incomplete(_)))
                    ));
                });

                let pending_tamper = Fixture::create();
                pending_tamper.write("input", b"original");
                pending_tamper.write(&rel, b"pub fn ok() {}\n");
                with_silent_watch(&pending_tamper, &[], |snapshot, _send| {
                    let edit = fixture_edit(&mutant, "input", 0, 8, "original", "mutated");
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", "printf '%s' \"$2\" > \"$1\"", "_"])
                        .arg(pending_tamper.paths.root.join(&rel))
                        .arg(&edited);
                    assert!(matches!(
                        run(snapshot, &mut cmd, slice::from_ref(&edit)),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains(&rel)
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });
            }

            #[test]
            fn attests_incomplete_active_boundary_without_os_events(
                stem in "[a-z]{2,8}",
                mutant in "[a-k]{2,8}",
            ) {
                let rel = format!("src/{stem}.rs");

                let foreign_fixture = Fixture::create();
                foreign_fixture.write("input", b"original");
                foreign_fixture.write(&rel, b"pub fn ok() {}\n");
                let foreign_target = foreign_fixture.paths.root.join(&rel);
                with_silent_watch_on_marker(
                    &foreign_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 5 {
                            let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                ModifyKind::Data(DataChange::Content),
                            ))
                            .add_path(foreign_target.clone())));
                        }
                    },
                    |snapshot, _send| {
                        let edit = fixture_edit(&mutant, "input", 0, 8, "original", "mutated");
                        let mut cmd = invoke("exit-active");
                        cmd.current_dir(&foreign_fixture.paths.root)
                            .env("RTI_TEST_MUTANT", &mutant);
                        assert!(matches!(
                            run(snapshot, &mut cmd, slice::from_ref(&edit)),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    },
                );

                let active_fixture = Fixture::create();
                active_fixture.write("input", b"original");
                active_fixture.write(&rel, b"pub fn ok() {}\n");
                let active_target = active_fixture.paths.root.join("input");
                with_silent_watch_on_marker(
                    &active_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 5 {
                            let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                ModifyKind::Data(DataChange::Content),
                            ))
                            .add_path(active_target.clone())));
                        }
                    },
                    |snapshot, _send| {
                        let edit = fixture_edit(&mutant, "input", 0, 8, "original", "mutated");
                        let mut cmd = invoke("exit-active");
                        cmd.current_dir(&active_fixture.paths.root)
                            .env("RTI_TEST_MUTANT", &mutant);
                        assert!(matches!(
                            run(snapshot, &mut cmd, slice::from_ref(&edit)),
                            Err(CheckoutError::CampaignIncompleteActive {
                                id,
                                pending: 0,
                                status,
                                stderr,
                            }) if id.as_inner() == &mutant
                                && !status.is_empty()
                                && stderr.is_empty()
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Incomplete(_)))
                        ));
                    },
                );
            }
        }
    }

    mod recovery_lock {
        mod drop {
            #![expect(
                clippy::expect_used,
                reason = "generated lock filenames create valid temporary files"
            )]
            use super::super::super::RecoveryLock;
            use crate::checkout::test_support::cases;
            use proptest::prelude::*;
            use std::fs::OpenOptions;

            proptest! {
                #![proptest_config(cases(4))]
                #[test]
                fn releases_lock_on_drop_despite_inherited_descriptor(stem in "[a-z]{2,8}") {
                    let dir = tempfile::tempdir().expect("tempdir");
                    let path = dir.path().join(format!("{stem}.lock"));
                    let file = OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .open(&path)
                        .expect("open lock");
                    file.try_lock().expect("lock");
                    let inherited = file.try_clone().expect("clone fd");
                    let guard = RecoveryLock(file);
                    let probe = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&path)
                        .expect("open probe");
                    prop_assert!(probe.try_lock().is_err());
                    drop(guard);
                    prop_assert!(probe.try_lock().is_ok());
                    drop((probe, inherited));
                }
            }
        }
    }

    mod run_with_timeout {
        #![expect(
            clippy::expect_used,
            reason = "generated ASCII payloads echo cleanly under checkout supervision"
        )]
        use super::super::{TimedOutput, TimeoutBudget, run_with_timeout};
        use crate::checkout::test_support::{
            Fixture, cases, checkout, with_silent_watch, with_silent_watch_on_marker,
        };
        use crate::checkout::{CheckoutError, CheckoutFailure};
        use notify::event::{DataChange, ModifyKind};
        use notify::{Event, EventKind};
        use proptest::prelude::*;
        use std::fs;
        use std::io::ErrorKind;
        use std::os::unix::fs::symlink;
        use std::path::PathBuf;
        use std::process::Command;
        use std::thread;
        use std::time::{Duration, Instant};

        proptest! {
            #![proptest_config(cases(2))]
            #[test]
            fn captures_stdout_and_detects_tampering(
                stem in "[a-z]{2,8}",
                token in "[a-z0-9]{1,12}",
            ) {
                let fixture = Fixture::create();
                let rel = format!("src/{stem}.rs");
                fixture.write(&rel, b"pub fn ok() {}\n");
                let snapshot = checkout(&fixture);
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "printf '%s' \"$1\"", "_", &token]);
                let outcome = run_with_timeout(
                    &snapshot,
                    &mut cmd,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                )
                .expect("supervised timeout run");
                let matched = matches!(
                    outcome,
                    TimedOutput::Exited(output)
                        if output.status.success() && output.stdout == token.as_bytes()
                );
                prop_assert!(matched);

                let mut tamper = Command::new("/bin/sh");
                tamper
                    .args(["-c", "printf 'tampered' > \"$1\"", "_"])
                    .arg(fixture.paths.root.join(&rel));
                let tamper_outcome = run_with_timeout(
                    &snapshot,
                    &mut tamper,
                    TimeoutBudget::try_new(12_000, 12_000).expect("valid budget"),
                );
                match tamper_outcome {
                    Err(CheckoutError::Failure(CheckoutFailure::Superseded(_))) => {}
                    Ok(TimedOutput::Exited(out)) => {
                        return Err(TestCaseError::fail(format!(
                            "expected Superseded tampering error, got Exited({out:?})"
                        )));
                    }
                    Ok(TimedOutput::TimedOut(out)) => {
                        return Err(TestCaseError::fail(format!(
                            "expected Superseded tampering error, got TimedOut({out:?})"
                        )));
                    }
                    Err(other) => {
                        return Err(TestCaseError::fail(format!(
                            "expected Superseded tampering error, got Err({other:?})"
                        )));
                    }
                }
                prop_assert!(matches!(
                    snapshot.check(),
                    Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                ));
            }

            #[test]
            fn terminates_on_idle_timeout_before_hard_deadline(
                token in "[a-z0-9]{1,8}",
            ) {
                let fixture = Fixture::create();
                let snapshot = checkout(&fixture);
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "printf '%s' \"$1\"; sleep 0.6", "_", &token]);
                let outcome = run_with_timeout(
                    &snapshot,
                    &mut cmd,
                    TimeoutBudget::try_new(80, 5_000).expect("valid budget"),
                )
                .expect("idle timeout returns TimedOut");
                match outcome {
                    TimedOutput::TimedOut(output) => {
                        prop_assert_eq!(output.stdout, token.as_bytes());
                    }
                    TimedOutput::Exited(output) => {
                        return Err(TestCaseError::fail(format!(
                            "expected idle TimedOut with prefix {token:?}, got Exited({output:?})"
                        )));
                    }
                }
            }

            #[test]
            fn terminates_on_hard_timeout_despite_periodic_output(
                token in "[a-z0-9]{1,8}",
            ) {
                let fixture = Fixture::create();
                let snapshot = checkout(&fixture);
                let mut cmd = Command::new("/bin/sh");
                cmd.args([
                    "-c",
                    "i=0; while [ \"$i\" -lt 200 ]; do printf '%s' \"$1\"; sleep 0.02; i=$((i + 1)); done",
                    "_",
                    &token,
                ]);
                let outcome = run_with_timeout(
                    &snapshot,
                    &mut cmd,
                    TimeoutBudget::try_new(1_000, 1_000).expect("valid budget"),
                )
                .expect("hard timeout returns TimedOut");
                let timed_ok = matches!(
                    outcome,
                    TimedOutput::TimedOut(output) if output.stdout.starts_with(token.as_bytes())
                );
                prop_assert!(timed_ok);
            }

            #[test]
            fn enforces_timeouts_spawn_and_midflight_cancel_without_os_events(
                stem in "[a-z]{2,8}",
                token in "[a-z0-9]{1,8}",
            ) {
                let rel = format!("src/{stem}.rs");
                let fixture = Fixture::create();
                fixture.write(&rel, b"pub fn ok() {}\n");
                with_silent_watch(&fixture, &[], |snapshot, _send| {
                    let mut missing = Command::new("/nonexistent-rti-prop-binary");
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut missing,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        ),
                        Err(CheckoutError::Io(err)) if err.kind() == ErrorKind::NotFound
                    ));

                    // ~360ms total (> 250ms idle) requires idle renewal to complete cleanly.
                    let mut steady = Command::new("/bin/sh");
                    steady.args([
                        "-c",
                        "i=0; while [ \"$i\" -lt 12 ]; do printf '%s' \"$1\"; sleep 0.03; i=$((i + 1)); done",
                        "_",
                        &token,
                    ]);
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut steady,
                            TimeoutBudget::try_new(250, 5_000).expect("valid budget"),
                        )
                        .expect("steady periodic output must exit cleanly"),
                        TimedOutput::Exited(output)
                            if output.status.success() && output.stdout == token.repeat(12).as_bytes()
                    ));

                    let mut hard_cmd = Command::new("/bin/sh");
                    hard_cmd.args([
                        "-c",
                        "i=0; while [ \"$i\" -lt 200 ]; do printf x; sleep 0.02; i=$((i + 1)); done",
                    ]);
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut hard_cmd,
                            TimeoutBudget::try_new(250, 250).expect("valid budget"),
                        )
                        .expect("hard timeout must return TimedOut"),
                        TimedOutput::TimedOut(output) if !output.stdout.is_empty()
                    ));

                    let mut idle_ctrl = Command::new("/bin/sh");
                    idle_ctrl.args([
                        "-c",
                        "trap 'printf term-caught; exit 0' TERM; printf '%s\\n' \"$1\"; sleep 30 & wait",
                        "_",
                        &token,
                    ]);
                    let expected_ctrl = format!("{token}\nterm-caught");
                    let idle_started = Instant::now();
                    let idle_out = run_with_timeout(
                        snapshot,
                        &mut idle_ctrl,
                        TimeoutBudget::try_new(500, 5_000).expect("valid budget"),
                    )
                    .expect("idle control must return TimedOut");
                    assert!(
                        idle_started.elapsed() < Duration::from_secs(3),
                        "idle timeout must fire well before the hard deadline",
                    );
                    assert!(matches!(
                        idle_out,
                        TimedOutput::TimedOut(output) if output.stdout == expected_ctrl.as_bytes()
                    ));
                });

                let cancel_fixture = Fixture::create();
                cancel_fixture.write(&rel, b"pub fn ok() {}\n");
                let cancel_target = cancel_fixture.paths.root.join(&rel);
                fs::create_dir_all(cancel_fixture.paths.root.join("target")).expect("target dir");
                let ready_file = cancel_fixture.paths.root.join("target/cancel-ready");
                with_silent_watch(&cancel_fixture, &[], |snapshot, send| {
                    let sender = send.clone();
                    let target = cancel_target.clone();
                    let ready = ready_file.clone();
                    let started = Instant::now();
                    let err = thread::scope(|scope| {
                        let injector = scope.spawn(move || {
                            let wait_start = Instant::now();
                            while !ready.exists() && wait_start.elapsed() < Duration::from_secs(4) {
                                thread::sleep(Duration::from_millis(5));
                            }
                            let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                ModifyKind::Data(DataChange::Content),
                            ))
                            .add_path(target)));
                        });
                        let mut sleeper = Command::new("/bin/sh");
                        sleeper
                            .args(["-c", "touch \"$1\" && exec sleep 30", "_"])
                            .arg(&ready_file);
                        let outcome = run_with_timeout(
                            snapshot,
                            &mut sleeper,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        );
                        injector.join().expect("injector finished");
                        outcome
                    })
                    .err()
                    .expect("mid-flight event cancels child");
                    assert!(
                        started.elapsed() < Duration::from_secs(3),
                        "mid-flight cancellation must stop child well before timeout",
                    );
                    assert!(matches!(
                        err,
                        CheckoutError::Failure(CheckoutFailure::Superseded(_))
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                    let mut follow_up = Command::new("/bin/sh");
                    follow_up.args(["-c", "printf skipped"]);
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut follow_up,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        ),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });
            }

            #[test]
            fn enforces_attestation_seeds_identity_and_trailing_boundary_without_os_events(
                stem in "[a-z]{2,8}",
                token in "[a-z0-9]{1,8}",
            ) {
                let rel = format!("src/{stem}.rs");
                let rel_link = format!("src/{stem}_link.rs");
                let existing_seed = PathBuf::from(format!("proptest-regressions/{stem}_old.txt"));
                let new_seed = PathBuf::from(format!("proptest-regressions/{stem}_new.txt"));
                let fixture = Fixture::create();
                fixture.write(&rel, b"pub fn ok() {}\n");
                fixture.write(
                    &format!("proptest-regressions/{stem}_old.txt"),
                    format!("cc {token}\n").as_bytes(),
                );
                with_silent_watch(
                    &fixture,
                    &[existing_seed.clone(), new_seed.clone()],
                    |snapshot, _send| {
                        let mut create_seed = Command::new("/bin/sh");
                        create_seed
                            .args(["-c", "printf 'cc %s\\n' \"$1\" > \"$2\"", "_", &token])
                            .arg(fixture.paths.root.join(&new_seed));
                        assert!(matches!(
                            run_with_timeout(
                                snapshot,
                                &mut create_seed,
                                TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                            )
                            .expect("new permitted seed must pass"),
                            TimedOutput::Exited(output) if output.status.success()
                        ));

                        let mut append_seed = Command::new("/bin/sh");
                        append_seed
                            .args(["-c", "printf 'cc more\\n' >> \"$1\"", "_"])
                            .arg(fixture.paths.root.join(&existing_seed));
                        assert!(matches!(
                            run_with_timeout(
                                snapshot,
                                &mut append_seed,
                                TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                            )
                            .expect("in-place seed append must pass"),
                            TimedOutput::Exited(output) if output.status.success()
                        ));

                        let mut swap_seed = Command::new("/bin/sh");
                        swap_seed
                            .args(["-c", "cp \"$1\" \"$2\" && mv \"$2\" \"$1\"", "_"])
                            .arg(fixture.paths.root.join(&existing_seed))
                            .arg(fixture.paths.root.join("target/seed_swap.txt"));
                        assert!(matches!(
                            run_with_timeout(
                                snapshot,
                                &mut swap_seed,
                                TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                            ),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                if detail.contains("captured file identity")
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    },
                );

                // Pre-timeout edit with generous idle margin.
                let timeout_fixture = Fixture::create();
                timeout_fixture.write(&rel, b"pub fn ok() {}\n");
                let target_path = timeout_fixture.paths.root.join(&rel);
                with_silent_watch(&timeout_fixture, &[], |snapshot, _send| {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args([
                        "-c",
                        "printf 'edited_%s' \"$1\" > \"$2\" && printf 'written\\n' && exec sleep 30",
                        "_",
                        &token,
                    ])
                    .arg(&target_path);
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut cmd,
                            TimeoutBudget::try_new(500, 5_000).expect("valid budget"),
                        ),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains(&rel)
                    ));
                    assert_eq!(
                        fs::read(&target_path).expect("read tampered"),
                        format!("edited_{token}").as_bytes()
                    );
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });

                let link_fixture = Fixture::create();
                link_fixture.write(&rel, b"pub fn ok() {}\n");
                let link_path = link_fixture.paths.root.join(&rel_link);
                symlink(format!("{stem}.rs"), &link_path).expect("create symlink");
                with_silent_watch(&link_fixture, &[], |snapshot, _send| {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args([
                        "-c",
                        "ln -s \"$3\" \"$2\" && mv \"$2\" \"$1\"",
                        "_",
                    ])
                    .arg(&link_path)
                    .arg(link_fixture.paths.root.join("target/link_swap.rs"))
                    .arg(format!("{stem}.rs"));
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut cmd,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        ),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains("captured file identity")
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });

                let del_fixture = Fixture::create();
                del_fixture.write(&rel, b"pub fn ok() {}\n");
                with_silent_watch(&del_fixture, &[], |snapshot, _send| {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", "rm \"$1\"", "_"])
                        .arg(del_fixture.paths.root.join(&rel));
                    assert!(matches!(
                        run_with_timeout(
                            snapshot,
                            &mut cmd,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        ),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains(&rel)
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });

                let trail_fixture = Fixture::create();
                trail_fixture.write(&rel, b"pub fn ok() {}\n");
                let trail_target = trail_fixture.paths.root.join(&rel);
                with_silent_watch_on_marker(
                    &trail_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 2 {
                            let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                ModifyKind::Data(DataChange::Content),
                            ))
                            .add_path(trail_target.clone())));
                        }
                    },
                    |snapshot, _send| {
                        let mut cmd = Command::new("/bin/sh");
                        cmd.args(["-c", "printf clean"]);
                        assert!(matches!(
                            run_with_timeout(
                                snapshot,
                                &mut cmd,
                                TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                            ),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    },
                );
            }

            #[test]
            fn distinguishes_real_leader_echild_from_non_echild_poll_errors_across_tokens(
                token in "[a-z]{2,8}",
            ) {
                use super::super::{exited, run_with_timeout_with_poll};
                use rustix::io::Errno;
                use rustix::process::{Pid, WaitOptions, test_kill_process, waitpid};
                use std::thread;
                use std::time::{Duration, Instant};

                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"pub fn ok() {}\n");

                with_silent_watch(&fixture, &[], |snapshot, _send| {
                    let mut fast = Command::new("/bin/sh");
                    fast.args(["-c", "exit 0"]);
                    let mut reaped_once = false;
                    let err = run_with_timeout_with_poll(
                        snapshot,
                        &mut fast,
                        TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        |child| {
                            if !reaped_once {
                                reaped_once = true;
                                let pid = Pid::from_raw(
                                    i32::try_from(child.id()).expect("pid fits i32"),
                                )
                                .expect("positive pid");
                                let _reaped = waitpid(Some(pid), WaitOptions::empty())
                                    .expect("reap externally")
                                    .expect("exited");
                            }
                            exited(child)
                        },
                    )
                    .err()
                .expect("real kernel ECHILD must propagate");
                    assert!(matches!(err, CheckoutError::Errno(Errno::CHILD)));
                });

                with_silent_watch(&fixture, &[], |snapshot, _send| {
                    let ready = fixture.paths.root.join(format!("target/poll-err-{token}"));
                    let mut live = Command::new("/bin/sh");
                    live.args(["-c", "sleep 30 & : > \"$1\"; wait", "_"])
                        .arg(&ready);
                    let mut live_pid_raw = None;
                    let err = run_with_timeout_with_poll(
                        snapshot,
                        &mut live,
                        TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        |child| {
                            let wait = Instant::now();
                            while !ready.exists() && wait.elapsed() < Duration::from_secs(4) {
                                thread::sleep(Duration::from_millis(5));
                            }
                            live_pid_raw = Some(child.id());
                            Err(CheckoutError::Errno(Errno::INVAL))
                        },
                    )
                    .err()
                .expect("non-ECHILD poll error must propagate");
                    assert!(matches!(err, CheckoutError::Errno(Errno::INVAL)));
                    let live_pid = Pid::from_raw(
                        i32::try_from(live_pid_raw.expect("saw child")).expect("pid fits i32"),
                    )
                    .expect("positive pid");
                    assert_eq!(test_kill_process(live_pid), Err(Errno::SRCH));
                });
            }
        }
    }

    mod run_bounded {
        #![expect(
            clippy::expect_used,
            reason = "generated ASCII payloads echo cleanly through /bin/sh"
        )]
        use super::super::{CheckoutError, TimedOutput, TimeoutBudget, run_bounded};
        use crate::checkout::test_support::cases;
        use proptest::prelude::*;
        use std::io::ErrorKind;
        use std::process::Command;
        use std::time::{Duration, Instant};

        const MIN_EXIT_CODE: i32 = 1;
        const MAX_EXIT_CODE: i32 = 20;
        const MIN_SLEEP_SECS: u8 = 5;
        const MAX_SLEEP_SECS: u8 = 8;
        const MIN_BUDGET_SECS: u8 = 5;
        const MAX_BUDGET_SECS: u8 = 8;

        proptest! {
            #![proptest_config(cases(3))]
            #[test]
            fn echoes_arbitrary_ascii_token_and_enforces_hard_deadline(
                token in "[a-z0-9]{1,12}",
            ) {
                let mut cmd = Command::new("/bin/sh");
                cmd.env("RTI_PARENT_EVIDENCE", "should-be-stripped").args([
                    "-c",
                    "printf '%s:%s' \"$1\" \"$RTI_PARENT_EVIDENCE\"",
                    "_",
                    &token,
                ]);
                let outcome = run_bounded(
                    &mut cmd,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                )
                .expect("bounded run");
                let expected = format!("{token}:");
                let matched = matches!(
                    outcome,
                    TimedOutput::Exited(output)
                        if output.status.success() && output.stdout == expected.as_bytes()
                );
                prop_assert!(matched);

                let mut noisy = Command::new("/bin/sh");
                noisy.args([
                    "-c",
                    "i=0; while [ \"$i\" -lt 200 ]; do printf '%s' \"$1\"; sleep 0.02; i=$((i + 1)); done",
                    "_",
                    &token,
                ]);
                let timed = run_bounded(
                    &mut noisy,
                    TimeoutBudget::try_new(1_000, 1_000).expect("valid budget"),
                )
                .expect("hard timeout");
                let timed_ok = matches!(
                    timed,
                    TimedOutput::TimedOut(output) if output.stdout.starts_with(token.as_bytes())
                );
                prop_assert!(timed_ok);
            }

            #[test]
            fn terminates_on_idle_timeout_after_emitting_generated_token(
                token in "[a-z0-9]{1,8}",
            ) {
                let mut stalling = Command::new("/bin/sh");
                stalling.args([
                    "-c",
                    "trap 'printf term-caught; exit 0' TERM; sleep 30 & printf '%s\\n' \"$1\"; wait",
                    "_",
                    &token,
                ]);
                let started = Instant::now();
                let outcome = run_bounded(
                    &mut stalling,
                    TimeoutBudget::try_new(450, 5_000).expect("valid budget"),
                )
                .expect("idle timeout returns TimedOut");
                prop_assert!(started.elapsed() < Duration::from_secs(3));
                let expected = format!("{token}\nterm-caught");
                match outcome {
                    TimedOutput::TimedOut(output) => {
                        prop_assert_eq!(output.stdout, expected.as_bytes());
                    }
                    TimedOutput::Exited(output) => {
                        return Err(TestCaseError::fail(format!(
                            "expected idle TimedOut with prefix {token:?}, got Exited({output:?})"
                        )));
                    }
                }
            }

            #[test]
            fn renews_idle_deadline_on_periodic_generated_token_until_exit(
                token in "[a-z0-9]{1,8}",
            ) {
                let mut steady = Command::new("/bin/sh");
                steady.args([
                    "-c",
                    "i=0; while [ \"$i\" -lt 5 ]; do printf '%s' \"$1\"; sleep 0.04; i=$((i + 1)); done",
                    "_",
                    &token,
                ]);
                let exited = run_bounded(
                    &mut steady,
                    TimeoutBudget::try_new(120, 5_000).expect("valid budget"),
                )
                .expect("steady periodic output must complete cleanly");
                let expected = token.repeat(5);
                let ok = matches!(
                    exited,
                    TimedOutput::Exited(output)
                        if output.status.success() && output.stdout == expected.as_bytes()
                );
                prop_assert!(ok);
            }

            #[test]
            fn captures_stderr_nonzero_exit_and_spawn_not_found(
                err_token in "[a-z0-9]{1,12}",
                exit_code in MIN_EXIT_CODE..=MAX_EXIT_CODE,
                missing_name in "rti_missing_[a-z]{2,8}",
            ) {
                let mut failing = Command::new("/bin/sh");
                failing.args([
                    "-c",
                    "printf '%s' \"$1\" >&2; exit \"$2\"",
                    "_",
                    &err_token,
                    &exit_code.to_string(),
                ]);
                let outcome = run_bounded(
                    &mut failing,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                )
                .expect("nonzero command exits");
                let matched_err = matches!(
                    outcome,
                    TimedOutput::Exited(output)
                        if output.status.code() == Some(exit_code)
                            && output.stderr == err_token.as_bytes()
                );
                prop_assert!(matched_err);

                let mut missing = Command::new(format!("/{missing_name}"));
                let spawn_outcome = run_bounded(
                    &mut missing,
                    TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                );
                let is_not_found = matches!(
                    spawn_outcome,
                    Err(CheckoutError::Io(io_err)) if io_err.kind() == ErrorKind::NotFound
                );
                prop_assert!(is_not_found);
            }

            #[test]
            fn returns_interrupted_when_signal_latched(
                sleep_secs in MIN_SLEEP_SECS..=MAX_SLEEP_SECS,
                budget_secs in MIN_BUDGET_SECS..=MAX_BUDGET_SECS,
            ) {
                use std::env;

                const PROBE: &str =
                    "checkout::campaign::test_support::assert_run_bounded_returns_interrupted_on_sigterm";
                let out = Command::new(env::current_exe().expect("test binary"))
                    .args(["--exact", PROBE, "--ignored"])
                    .env("RTI_TEST_SLEEP_SECS", sleep_secs.to_string())
                    .env("RTI_TEST_BUDGET_SECS", budget_secs.to_string())
                    .output()
                    .expect("run interrupted probe");
                prop_assert!(
                    out.status.success(),
                    "interrupted probe failed:\nstdout: {}\nstderr: {}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr),
                );
                prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }

            #[test]
            fn stops_and_reaps_child_on_injected_poll_error(
                token in "[a-z0-9]{2,8}",
            ) {
                use super::super::run_bounded_with_poll;
                use rustix::io::Errno;
                use rustix::process::{Pid, WaitOptions, test_kill_process, waitpid};
                use std::fs;
                use std::io;
                use std::thread;

                const EXIT_OK: i32 = 0;

                let dir = tempfile::tempdir().expect("tempdir");

                for use_io in [false, true] {
                    let ready = dir.path().join(format!("ready-{use_io}"));
                    let marker = dir.path().join(format!("term-{use_io}"));
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args([
                        "-c",
                        "trap 'printf \"%s\" \"$3\" > \"$2\"; exit 0' TERM; sleep 30 & : > \"$1\"; wait",
                        "_",
                    ])
                    .arg(&ready)
                    .arg(&marker)
                    .arg(&token);
                    let mut recorded_pid = None;
                    let outcome = run_bounded_with_poll(
                        &mut cmd,
                        TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        |child| {
                            let started = Instant::now();
                            while !ready.exists() && started.elapsed() < Duration::from_secs(4) {
                                thread::sleep(Duration::from_millis(5));
                            }
                            recorded_pid = Some(child.id());
                            if use_io {
                                Err(CheckoutError::Io(io::Error::other("poll-io")))
                            } else {
                                Err(CheckoutError::Errno(Errno::INVAL))
                            }
                        },
                    );
                    let is_expected_err = if use_io {
                        matches!(
                            &outcome,
                            Err(CheckoutError::Io(io_err)) if io_err.to_string() == "poll-io"
                        )
                    } else {
                        matches!(outcome, Err(CheckoutError::Errno(Errno::INVAL)))
                    };
                    prop_assert!(is_expected_err);
                    let pid = Pid::from_raw(
                        i32::try_from(recorded_pid.expect("poll saw child")).expect("pid fits i32"),
                    )
                    .expect("positive pid");
                    prop_assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
                    prop_assert_eq!(fs::read(&marker).ok(), Some(token.as_bytes().to_vec()));
                }

                for use_io in [false, true] {
                    let echild_ready = dir.path().join(format!("echild-ready-{use_io}"));
                    let echild_marker = dir.path().join(format!("echild-term-{use_io}"));
                    let mut echild_cmd = Command::new("/bin/sh");
                    echild_cmd
                        .args([
                            "-c",
                            "trap 'printf term > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.1",
                            "_",
                        ])
                        .arg(&echild_ready)
                        .arg(&echild_marker);
                    let mut echild_pid = None;
                    let echild_outcome = run_bounded_with_poll(
                        &mut echild_cmd,
                        TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        |child| {
                            let started = Instant::now();
                            while !echild_ready.exists()
                                && started.elapsed() < Duration::from_secs(4)
                            {
                                thread::sleep(Duration::from_millis(5));
                            }
                            echild_pid = Some(child.id());
                            if use_io {
                                Err(CheckoutError::Io(io::Error::from_raw_os_error(
                                    Errno::CHILD.raw_os_error(),
                                )))
                            } else {
                                Err(CheckoutError::Errno(Errno::CHILD))
                            }
                        },
                    );
                    let is_expected_echild = if use_io {
                        matches!(
                            &echild_outcome,
                            Err(CheckoutError::Io(io_err))
                                if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                        )
                    } else {
                        matches!(echild_outcome, Err(CheckoutError::Errno(Errno::CHILD)))
                    };
                    prop_assert!(is_expected_echild);
                    let unowned_pid = Pid::from_raw(
                        i32::try_from(echild_pid.expect("poll saw echild")).expect("pid fits i32"),
                    )
                    .expect("positive pid");
                    let (_reaped_pid, status) = waitpid(Some(unowned_pid), WaitOptions::empty())
                        .expect("reap echild test child")
                        .expect("child exited cleanly");
                    prop_assert_eq!(status.exit_status(), Some(EXIT_OK));
                    prop_assert!(!echild_marker.exists());
                }
            }

            #[test]
            fn stop_with_poll_propagates_echild_lost_ownership_across_tokens(
                token in "[a-z0-9]{2,8}",
            ) {
                use super::super::{StopOutcome, reap, stop_with_poll};
                use rustix::io::Errno;
                use rustix::process::{Pid, test_kill_process};
                use std::env;
                use std::fs;
                use std::os::unix::process::CommandExt as _;
                use std::process::Stdio;
                use std::thread;

                const EXIT_OK: i32 = 0;
                const LEADER_PROBE: &str = "checkout::campaign::test_support::assert_leader_forwards_sigterm_to_isolated_descendant";

                let dir = tempfile::tempdir().expect("tempdir");

                let entry_ready = dir.path().join("entry-ready");
                let entry_marker = dir.path().join("entry-term");
                let mut entry_cmd = Command::new("/bin/sh");
                entry_cmd
                    .args([
                        "-c",
                        "trap 'printf \"%s\" \"$3\" > \"$2\"; exit 9' TERM; : > \"$1\"; sleep 0.1",
                        "_",
                    ])
                    .arg(&entry_ready)
                    .arg(&entry_marker)
                    .arg(&token)
                    .process_group(0);
                let mut entry_child = entry_cmd.spawn().expect("spawn entry echild");
                let wait_entry = Instant::now();
                while !entry_ready.exists() && wait_entry.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                let entry_outcome = stop_with_poll(&entry_child, Duration::from_secs(5), |_| {
                    Err(CheckoutError::Errno(Errno::CHILD))
                });
                let entry_status = entry_child.wait().expect("reap entry child");
                prop_assert_eq!(entry_outcome, StopOutcome::LostOwnership);
                prop_assert_eq!(entry_status.code(), Some(EXIT_OK));
                prop_assert!(!entry_marker.exists());

                let mid_ready = dir.path().join("mid-ready");
                let mid_marker = dir.path().join("mid-term");
                let mut mid_cmd = Command::new("/bin/sh");
                mid_cmd
                    .args([
                        "-c",
                        "trap 'sleep 0.05; printf \"%s\" \"$3\" > \"$2\"; exit 0' TERM; sleep 30 & : > \"$1\"; wait",
                        "_",
                    ])
                    .arg(&mid_ready)
                    .arg(&mid_marker)
                    .arg(&token)
                    .process_group(0);
                let mut mid_child = mid_cmd.spawn().expect("spawn mid-grace echild");
                let wait_mid = Instant::now();
                while !mid_ready.exists() && wait_mid.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(5));
                }
                let mut first_call = true;
                let mid_started = Instant::now();
                let mid_outcome = stop_with_poll(&mid_child, Duration::from_secs(5), |_| {
                    if first_call {
                        first_call = false;
                        Ok(false)
                    } else {
                        Err(CheckoutError::Errno(Errno::CHILD))
                    }
                });
                let mid_status = mid_child.wait().expect("reap mid-grace child");
                prop_assert_eq!(mid_outcome, StopOutcome::LostOwnership);
                prop_assert!(mid_started.elapsed() < Duration::from_secs(2));
                prop_assert_eq!(mid_status.code(), Some(EXIT_OK));
                prop_assert_eq!(fs::read(&mid_marker).ok(), Some(token.as_bytes().to_vec()));

                // Grace-end ECHILD returns LostOwnership right before SIGKILL.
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
                let grace = Duration::from_millis(35);
                let grace_started = Instant::now();
                let end_outcome = stop_with_poll(&end_child, grace, |_| {
                    if grace_started.elapsed() < grace {
                        Ok(false)
                    } else {
                        Err(CheckoutError::Errno(Errno::CHILD))
                    }
                });
                let end_status = end_child.wait().expect("reap grace-end child");
                prop_assert_eq!(end_outcome, StopOutcome::LostOwnership);
                prop_assert_eq!(end_status.code(), Some(EXIT_OK));

                // Non-ECHILD poll error preserves grace so an isolated descendant receives forwarded SIGTERM.
                let ready = dir.path().join("leader-ready");
                let desc_file = dir.path().join("leader-desc.pid");
                let forwarded = dir.path().join("leader-forwarded");
                let mut leader = Command::new(env::current_exe().expect("test binary"))
                    .args(["--exact", LEADER_PROBE, "--ignored"])
                    .env("RTI_TEST_READY_FILE", &ready)
                    .env("RTI_TEST_DESC_PID_FILE", &desc_file)
                    .env("RTI_TEST_FORWARDED_FILE", &forwarded)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .spawn()
                    .expect("spawn leader");
                let wait = Instant::now();
                while (!ready.exists() || !desc_file.exists())
                    && wait.elapsed() < Duration::from_secs(4)
                {
                    thread::sleep(Duration::from_millis(5));
                }
                let leader_out = stop_with_poll(&leader, Duration::from_millis(450), |_| {
                    Err(CheckoutError::Errno(Errno::INVAL))
                });
                let leader_status = reap(&mut leader).expect("reap leader");
                prop_assert_eq!(leader_out, StopOutcome::Owned);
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
            }

            #[test]
            fn stop_with_poll_and_finish_supervised_child_preserve_owned_and_lost_paths(
                token in "[a-z0-9]{2,8}",
                with_primary_err in any::<bool>(),
            ) {
                use super::super::{
                    StopOutcome, SupervisionOutcome, finish_supervised_child, stop_with_poll,
                };
                use rustix::io::Errno;
                use rustix::process::{Pid, test_kill_process};
                use std::io;
                use std::os::unix::process::CommandExt as _;

                const EXIT_OK: i32 = 0;

                let mut short_cmd = Command::new("/bin/sh");
                short_cmd.args(["-c", "exit 0"]).process_group(0);
                let mut short_child = short_cmd.spawn().expect("spawn short");
                let out_entry_ok = stop_with_poll(&short_child, Duration::from_millis(30), |_| Ok(true));
                let mut first_ok = true;
                let out_mid_ok = stop_with_poll(&short_child, Duration::from_secs(5), |_| {
                    if first_ok {
                        first_ok = false;
                        Ok(false)
                    } else {
                        Ok(true)
                    }
                });
                let out_expired = stop_with_poll(&short_child, Duration::from_millis(30), |_| Ok(false));
                let _reaped = short_child.wait().expect("reap short");
                prop_assert_eq!(out_entry_ok, StopOutcome::Owned);
                prop_assert_eq!(out_mid_ok, StopOutcome::Owned);
                prop_assert_eq!(out_expired, StopOutcome::Owned);

                // Unrelated Io(ECHILD) in NeedsStop still stops and reaps a live runner.
                let mut runner = Command::new("/bin/sh");
                runner.args(["-c", "sleep 30"]).process_group(0);
                let mut runner_child = runner.spawn().expect("spawn runner");
                let runner_pid = Pid::from_raw(i32::try_from(runner_child.id()).expect("pid"))
                    .expect("positive pid");
                let mut stop_ran = false;
                let unrelated = finish_supervised_child(
                    &mut runner_child,
                    SupervisionOutcome::<()>::NeedsStop(Err(CheckoutError::Io(
                        io::Error::from_raw_os_error(Errno::CHILD.raw_os_error()),
                    ))),
                    |_| {
                        stop_ran = true;
                        StopOutcome::Owned
                    },
                );
                prop_assert!(stop_ran);
                prop_assert_eq!(test_kill_process(runner_pid), Err(Errno::SRCH));
                let unrelated_ok = matches!(
                    &unrelated,
                    Err(CheckoutError::Io(io_err))
                        if io_err.raw_os_error() == Some(Errno::CHILD.raw_os_error())
                );
                prop_assert!(unrelated_ok);

                let mut live = Command::new("/bin/sh");
                live.args(["-c", "sleep 0.08"]).process_group(0);
                let mut live_child = live.spawn().expect("spawn live child");
                let supervised = if with_primary_err {
                    SupervisionOutcome::NeedsStop(Err(CheckoutError::Interrupted))
                } else {
                    SupervisionOutcome::NeedsStop(Ok(token))
                };
                let res = finish_supervised_child(&mut live_child, supervised, |_| {
                    StopOutcome::LostOwnership
                });
                let clean_status = live_child.wait().expect("child not reaped on LostOwnership");
                prop_assert_eq!(clean_status.code(), Some(EXIT_OK));
                let matched = if with_primary_err {
                    matches!(
                        res,
                        Err(CheckoutError::ProcessCleanupFailed { err, cleanup })
                            if matches!(*err, CheckoutError::Interrupted)
                                && matches!(*cleanup, CheckoutError::Errno(Errno::CHILD))
                    )
                } else {
                    matches!(res, Err(CheckoutError::Errno(Errno::CHILD)))
                };
                prop_assert!(matched);
            }
        }
    }

    /// Evidence for `TimeoutBudget`.
    mod timeout_budget {
        mod from_scaled_secs {
            use super::super::super::{Duration, TimeoutBudget};
            use crate::checkout::test_support::cases;
            use proptest::prelude::*;

            const ZERO: u64 = 0;
            const ONE: u64 = 1;
            const MAX_SECS: u64 = 10_000;
            const MAX_COUNT: u64 = 1_000;
            const MILLIS_PER_SEC: u64 = 1_000;
            const MAX_NON_SAT_SECS: u64 = 18_446_744_073_709_551;
            const MIN_SAT_SECS: u64 = 18_446_744_073_709_552;

            fn secs_strategy() -> impl Strategy<Value = u64> {
                prop_oneof![
                    Just(ZERO),
                    Just(ONE),
                    1..MAX_SECS,
                    Just(MAX_NON_SAT_SECS),
                    Just(MIN_SAT_SECS),
                    Just(u64::MAX),
                ]
            }

            fn count_strategy() -> impl Strategy<Value = u64> {
                prop_oneof![Just(ZERO), Just(ONE), 1..MAX_COUNT, Just(u64::MAX)]
            }

            proptest! {
                #![proptest_config(cases(64))]
                #[test]
                fn preserves_positive_ordered_bounds(
                    per_test_secs in secs_strategy(),
                    count in count_strategy(),
                    max_hard_secs in secs_strategy(),
                ) {
                    let expected_idle_secs = per_test_secs.max(ONE);
                    let expected_count = count.max(ONE);
                    let expected_cap_secs = max_hard_secs.max(expected_idle_secs);
                    let product = u128::from(expected_idle_secs)
                        .wrapping_mul(u128::from(expected_count));
                    let expected_hard_secs =
                        u64::try_from(product.min(u128::from(expected_cap_secs)))
                            .unwrap_or(expected_cap_secs);
                    let idle_ms = u128::from(expected_idle_secs)
                        .wrapping_mul(u128::from(MILLIS_PER_SEC));
                    let hard_ms = u128::from(expected_hard_secs)
                        .wrapping_mul(u128::from(MILLIS_PER_SEC));
                    let expected_idle = Duration::from_millis(
                        u64::try_from(idle_ms).unwrap_or(u64::MAX),
                    );
                    let expected_hard = Duration::from_millis(
                        u64::try_from(hard_ms).unwrap_or(u64::MAX),
                    );

                    let scaled = TimeoutBudget::from_scaled_secs(per_test_secs, count, max_hard_secs);
                    prop_assert_eq!(scaled.idle(), expected_idle);
                    prop_assert_eq!(scaled.hard(), expected_hard);
                    prop_assert!(scaled.idle() >= Duration::from_secs(ONE));
                    prop_assert!(scaled.idle() <= scaled.hard());
                }
            }
        }

        mod hard {
            use super::super::super::{Duration, TimeoutBudget, TimeoutBudgetError};
            use crate::checkout::test_support::cases;
            use proptest::prelude::*;

            const ZERO: u64 = 0;
            const MAX_MILLIS: u64 = 10_000;

            fn millis_strategy() -> impl Strategy<Value = u64> {
                prop_oneof![Just(ZERO), 1..MAX_MILLIS]
            }

            proptest! {
                #![proptest_config(cases(64))]
                #[test]
                fn matches_hard_millis_when_valid(
                    idle in millis_strategy(),
                    hard in millis_strategy(),
                ) {
                    match TimeoutBudget::try_new(idle, hard) {
                        Ok(budget) => {
                            prop_assert!(idle > 0 && idle <= hard);
                            prop_assert_eq!(budget.hard(), Duration::from_millis(hard));
                        }
                        Err(TimeoutBudgetError::ZeroIdle) => prop_assert_eq!(idle, 0),
                        Err(TimeoutBudgetError::IdleExceedsHard) => prop_assert!(idle > hard),
                    }
                }
            }
        }

        mod idle {
            use super::super::super::{Duration, TimeoutBudget, TimeoutBudgetError};
            use crate::checkout::test_support::cases;
            use proptest::prelude::*;

            const ZERO: u64 = 0;
            const MAX_MILLIS: u64 = 10_000;

            fn millis_strategy() -> impl Strategy<Value = u64> {
                prop_oneof![Just(ZERO), 1..MAX_MILLIS]
            }

            proptest! {
                #![proptest_config(cases(64))]
                #[test]
                fn matches_idle_millis_when_valid(
                    idle in millis_strategy(),
                    hard in millis_strategy(),
                ) {
                    match TimeoutBudget::try_new(idle, hard) {
                        Ok(budget) => {
                            prop_assert!(idle > 0 && idle <= hard);
                            prop_assert_eq!(budget.idle(), Duration::from_millis(idle));
                        }
                        Err(TimeoutBudgetError::ZeroIdle) => prop_assert_eq!(idle, 0),
                        Err(TimeoutBudgetError::IdleExceedsHard) => prop_assert!(idle > hard),
                    }
                }
            }
        }
    }
}
