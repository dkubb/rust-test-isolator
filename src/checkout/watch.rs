//! Drain asynchronous filesystem events before crossing mutation boundaries.
use std::cell::{OnceCell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RenameMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

use super::{CheckoutError, CheckoutFailure, GitTreeId, InputPaths, WatchBoundaryPhase, git};

/// Expected access to the one source file occupied by an active mutant.
#[derive(Clone, Copy)]
pub(super) enum Access<'source> {
    /// Only the runner may apply or restore this file during the write window.
    Write(&'source Path),
    /// The oracle reads these exact mutant bytes while external writes are forbidden.
    Checking(&'source Path, &'source [u8]),
}

/// Mode of a filesystem watcher marker barrier.
#[derive(Clone, Copy)]
enum FenceMode<'source> {
    /// Initial watcher registration barrier before source capture begins.
    Registration,
    /// Post-registration source-check barrier with optional active mutation access.
    SourceCheck(Option<Access<'source>>),
}

/// A comparable change time on one filesystem.
#[derive(Debug)]
struct FsClock {
    /// Device that stamped the inode.
    device: u64,
    /// Validated change time since the Unix epoch.
    changed: Duration,
}

impl FsClock {
    /// Validate raw filesystem clock components before constructing a duration.
    fn from_parts(device: u64, seconds: i64, nanos: i64) -> Option<Self> {
        let secs = u64::try_from(seconds).ok()?;
        let subsec = u32::try_from(nanos).ok()?;
        (subsec < 1_000_000_000).then_some(Self {
            device,
            changed: Duration::new(secs, subsec),
        })
    }

    /// Reject clocks that cannot identify an earlier filesystem write.
    fn sample(metadata: &fs::Metadata) -> Option<Self> {
        Self::from_parts(metadata.dev(), metadata.ctime(), metadata.ctime_nsec())
    }

    /// Require the same filesystem clock and a strictly earlier reading.
    fn predates(&self, cutoff: &Self) -> bool {
        self.device == cutoff.device && self.changed < cutoff.changed
    }
}

/// Device and inode identity distinguishing one physical filesystem object from replacement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileIdentity {
    /// Device identifier hosting the inode.
    dev: u64,
    /// Inode number on `dev`.
    ino: u64,
}

impl FileIdentity {
    /// Capture device and inode from standard filesystem metadata.
    pub(super) fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

/// File identity and clocks sampled before confirming a runner write.
#[derive(Debug, Eq, PartialEq)]
struct WriteStamp {
    /// Device and inode of the checked file.
    identity: FileIdentity,
    /// Seconds and nanoseconds of the last inode change.
    changed: (i64, i64),
    /// Seconds and nanoseconds of the last contents modification.
    modified: (i64, i64),
}

impl WriteStamp {
    /// Capture file identity and timestamps from one metadata sample.
    fn sample(file: &fs::Metadata) -> Self {
        Self {
            identity: FileIdentity::from_metadata(file),
            changed: (file.ctime(), file.ctime_nsec()),
            modified: (file.mtime(), file.mtime_nsec()),
        }
    }
}

/// Retains the native event stream and its first failure until the run exits.
#[derive(Debug)]
pub(super) struct Watch {
    /// The native subscription stays alive while this handle exists.
    _watcher: RecommendedWatcher,
    /// Ordered events from the OS adapter.
    events: Receiver<notify::Result<Event>>,
    /// Private location for event-stream boundary markers.
    markers: tempfile::TempDir,
    /// Paths and output exemptions used for each event.
    paths: InputPaths,
    /// Device and inode of the directory watched at registration.
    root_identity: FileIdentity,
    /// Original device and inode distinguish the native watcher's retained create flag from replacement.
    files: RefCell<BTreeMap<PathBuf, FileIdentity>>,
    /// Original Git input tree for disambiguating metadata-only notifications.
    source_tree: OnceCell<GitTreeId>,
    /// Last runner write confirmed on each mutated file.
    confirmed_write: RefCell<Option<(PathBuf, WriteStamp)>>,
    /// Filesystem clock sample from this checkout, taken before registration.
    registered_after: FsClock,
    /// First source violation prevents subsequent successful checks.
    failed: RefCell<Option<CheckoutFailure>>,
}

impl Watch {
    /// Subscribe first, then observe a marker before source capture starts.
    pub(super) fn start(paths: &InputPaths, state: &Path) -> Result<Self, CheckoutError> {
        let markers = tempfile::Builder::new()
            .prefix("watch-")
            .tempdir_in(state)?;
        let (tx, events) = mpsc::channel();
        let target = paths.root.join("target");
        let nested_targets: Vec<PathBuf> = paths
            .nested_targets
            .iter()
            .map(|dir| paths.root.join(dir))
            .collect();
        let marker_dir = markers.path().to_path_buf();
        let mut watcher = RecommendedWatcher::new(
            move |received: notify::Result<Event>| {
                if received.as_ref().is_ok_and(|event| {
                    Self::skip_target_data(event, &target, &nested_targets, &marker_dir)
                }) {
                    return;
                }
                drop(tx.send(received));
            },
            // inotify follows symlinks by default and fails on loops; Git records links, not targets.
            notify::Config::default().with_follow_symlinks(false),
        )?;
        let root_identity =
            Self::directory_identity(&paths.root).ok_or(CheckoutError::WatchRootInvalid)?;
        let marker_metadata = fs::symlink_metadata(markers.path())?;
        let registered_after =
            FsClock::sample(&marker_metadata).ok_or(CheckoutError::WatchClockInvalid)?;
        watcher.watch(&paths.root, RecursiveMode::Recursive)?;
        let watch = Self {
            _watcher: watcher,
            events,
            markers,
            paths: paths.clone(),
            root_identity,
            files: RefCell::default(),
            source_tree: OnceCell::new(),
            confirmed_write: RefCell::default(),
            registered_after,
            failed: RefCell::default(),
        };
        watch.fence(FenceMode::Registration)?;
        watch.check_root()?;
        Ok(watch)
    }

    /// Drop target-directory data writes before queueing them unless they touch marker state.
    fn skip_target_data(
        event: &Event,
        target: &Path,
        nested_targets: &[PathBuf],
        marker_dir: &Path,
    ) -> bool {
        !event.need_rescan()
            && matches!(event.kind, EventKind::Modify(ModifyKind::Data(_)))
            && !event.paths.is_empty()
            && event.paths.iter().all(|path| {
                (path.starts_with(target) || nested_targets.iter().any(|dir| path.starts_with(dir)))
                    && !path.starts_with(marker_dir)
            })
    }

    /// Read the identity of a real directory at the specified path.
    fn directory_identity(path: &Path) -> Option<FileIdentity> {
        let metadata = fs::symlink_metadata(path).ok()?;
        metadata
            .is_dir()
            .then(|| FileIdentity::from_metadata(&metadata))
    }

    /// Record native identity during the same walk used to construct the input tree.
    pub(super) fn capture_file(&self, path: &Path, meta: &fs::Metadata) {
        self.files
            .borrow_mut()
            .insert(path.to_owned(), FileIdentity::from_metadata(meta));
    }

    /// Determine whether a create flag names the same on-disk regular file captured at startup.
    fn same_file(&self, relative: &Path, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.is_file()
                && self.files.borrow().get(relative) == Some(&FileIdentity::from_metadata(&meta))
        })
    }

    /// Confirm that metadata describes the captured regular file or symlink identity at `relative`.
    pub(super) fn matches_captured_identity(&self, relative: &Path, meta: &fs::Metadata) -> bool {
        (meta.is_file() || meta.file_type().is_symlink())
            && self.files.borrow().get(relative) == Some(&FileIdentity::from_metadata(meta))
    }

    /// Confirm that metadata matches a captured identity, or is a newly created permitted seed.
    pub(super) fn permits_observed_identity(&self, relative: &Path, meta: &fs::Metadata) -> bool {
        if self.matches_captured_identity(relative, meta) {
            return true;
        }
        !self.files.borrow().contains_key(relative)
            && self.paths.seeds.contains(relative)
            && meta.is_file()
    }

    /// Determine whether an ambiguous notification names the same captured file or symlink.
    fn same_captured(&self, relative: &Path, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| self.matches_captured_identity(relative, &meta))
    }

    /// Bind working-source metadata after the private index is complete.
    pub(super) fn bind_tree(&self, tree: &GitTreeId) -> Result<(), CheckoutError> {
        if let Some(previous) = self.source_tree.get() {
            return Err(CheckoutError::SourceAlreadyCaptured {
                previous: previous.clone(),
            });
        }
        // Preceding `get()` confirmed the single-threaded cell is still empty.
        let _inserted = self.source_tree.set(tree.clone());
        Ok(())
    }

    /// Retain the inode clocks sampled by a successful lifecycle confirmation.
    pub(super) fn confirm_write(&self, path: &Path, file: &fs::Metadata) {
        *self.confirmed_write.borrow_mut() = Some((path.to_owned(), WriteStamp::sample(file)));
    }

    /// An old notification cannot describe a new write to a still-unchanged inode.
    fn retained_setup(&self, relative: &Path, path: &Path, kind: EventKind) -> bool {
        if Self::directory_identity(&self.paths.root) != Some(self.root_identity) {
            return false;
        }
        let historical = |metadata: &fs::Metadata| {
            FsClock::sample(metadata)
                .is_some_and(|observed| observed.predates(&self.registered_after))
        };
        let unchanged_parent = || {
            path.parent()
                .filter(|parent| parent.starts_with(&self.paths.root))
                .is_some_and(|parent| {
                    parent
                        .ancestors()
                        .take_while(|ancestor| ancestor.starts_with(&self.paths.root))
                        .all(|ancestor| {
                            fs::symlink_metadata(ancestor)
                                .is_ok_and(|directory| directory.is_dir() && historical(&directory))
                        })
                })
        };
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) if historical(&metadata) => metadata,
            Err(err)
                if err.kind() == ErrorKind::NotFound
                    && matches!(
                        kind,
                        EventKind::Create(_)
                            | EventKind::Remove(_)
                            | EventKind::Modify(
                                ModifyKind::Data(_)
                                    | ModifyKind::Metadata(_)
                                    | ModifyKind::Name(RenameMode::Any)
                            )
                    )
                    && !self.files.borrow().contains_key(relative) =>
            {
                return unchanged_parent();
            }
            Ok(_) | Err(_) => return false,
        };
        if metadata.is_dir() {
            return matches!(
                kind,
                EventKind::Create(CreateKind::Folder) | EventKind::Modify(ModifyKind::Metadata(_))
            ) && (relative.as_os_str().is_empty() || unchanged_parent())
                || (matches!(kind, EventKind::Remove(_)) && unchanged_parent());
        }
        matches!(
            kind,
            EventKind::Modify(ModifyKind::Data(_))
                | EventKind::Access(AccessKind::Close(AccessMode::Write))
                | EventKind::Remove(_)
        ) && self.matches_captured_identity(relative, &metadata)
            && unchanged_parent()
    }

    /// Classify one event and indicate whether the requested boundary arrived.
    fn observe(
        &self,
        received: notify::Result<Event>,
        access: Option<Access<'_>>,
        markers: &[tempfile::NamedTempFile],
    ) -> Result<bool, CheckoutError> {
        let event = received?;
        if event.need_rescan() {
            return Err(CheckoutError::WatchLostEvents);
        }
        if matches!(
            event.kind,
            EventKind::Access(AccessKind::Read | AccessKind::Open(_))
        ) {
            return Ok(false);
        }
        if matches!(
            event.kind,
            EventKind::Access(AccessKind::Close(AccessMode::Read))
        ) {
            return Ok(false);
        }
        if event.paths.is_empty() {
            return Err(CheckoutError::WatchEventWithoutPath);
        }
        let reached = markers
            .iter()
            .any(|marker| event.paths.iter().any(|path| path == marker.path()));
        for path in event.paths {
            self.observe_path(&path, event.kind, access)?;
        }
        Ok(reached)
    }

    /// Classify the named path using the current phase and captured input.
    fn observe_path(
        &self,
        path: &Path,
        kind: EventKind,
        access: Option<Access<'_>>,
    ) -> Result<(), CheckoutError> {
        let relative = path.strip_prefix(&self.paths.root)?;
        if self.paths.optional(relative) {
            return Ok(());
        }
        let retained = self.retained_setup(relative, path, kind);
        let retained_data = retained
            && matches!(
                kind,
                EventKind::Modify(ModifyKind::Data(_))
                    | EventKind::Access(AccessKind::Close(AccessMode::Write))
            )
            && self.files.borrow().contains_key(relative);
        if retained && !retained_data {
            return Ok(());
        }
        if self
            .paths
            .seeds
            .iter()
            .any(|seed| seed.starts_with(relative) && relative != seed)
            && relative
                .components()
                .any(|part| part.as_os_str() == "proptest-regressions")
            && path
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir())
            && matches!(
                kind,
                EventKind::Create(CreateKind::Folder) | EventKind::Modify(ModifyKind::Metadata(_))
            )
        {
            return Ok(());
        }
        if matches!(access, Some(Access::Write(authorized)) if relative == authorized)
            && matches!(
                kind,
                EventKind::Create(CreateKind::File)
                    | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_))
                    | EventKind::Access(AccessKind::Close(_))
            )
            && self.same_file(relative, path)
        {
            return Ok(());
        }
        let ambiguous = matches!(
            kind,
            EventKind::Modify(ModifyKind::Metadata(_)) | EventKind::Create(CreateKind::File)
        );
        let delayed_write = matches!(kind, EventKind::Modify(ModifyKind::Data(_)))
            && self
                .confirmed_write
                .borrow()
                .as_ref()
                .is_some_and(|(confirmed, prior)| {
                    confirmed == relative
                        && fs::symlink_metadata(path)
                            .is_ok_and(|file| file.is_file() && WriteStamp::sample(&file) == *prior)
                });
        let unchanged = match self.source_tree.get() {
            Some(tree) if ambiguous || delayed_write || retained_data => {
                let expected = match access {
                    Some(Access::Checking(active, bytes)) if relative == active => Some(bytes),
                    _ => None,
                };
                self.same_captured(relative, path)
                    && git::same_input(&self.paths.root, tree, relative, expected)?
            }
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        Err(self.superseded(format!(
            "superseded: unexpected {:?} at {}",
            kind,
            relative.display()
        )))
    }

    /// Latch a classified checkout failure at its observation site.
    ///
    /// Preserves the first `Superseded` witness; a confirmed `Superseded`
    /// witness upgrades an earlier latched `Incomplete` failure.
    pub(super) fn record_failure(&self, failure: CheckoutFailure) -> CheckoutError {
        let mut latched = self.failed.borrow_mut();
        let replace = match (&*latched, &failure) {
            (None, _) | (Some(CheckoutFailure::Incomplete(_)), CheckoutFailure::Superseded(_)) => {
                true
            }
            (Some(CheckoutFailure::Superseded(_)), _)
            | (Some(CheckoutFailure::Incomplete(_)), CheckoutFailure::Incomplete(_)) => false,
        };
        if replace {
            *latched = Some(failure.clone());
        }
        CheckoutError::Failure(failure)
    }

    /// Latch a source violation at its observation site.
    pub(super) fn superseded(&self, detail: String) -> CheckoutError {
        self.record_failure(CheckoutFailure::Superseded(detail))
    }

    /// Recover the first observation's provenance, including errors unrelated to source writes.
    pub(super) fn failure(&self, detail: String) -> CheckoutFailure {
        self.failed
            .borrow()
            .clone()
            .unwrap_or(CheckoutFailure::Incomplete(detail))
    }

    /// Latch failures so that draining the queue can never clear a violation.
    pub(super) fn remember<T>(&self, result: Result<T, CheckoutError>) -> Result<T, CheckoutError> {
        if let Err(err) = &result {
            self.failed
                .borrow_mut()
                .get_or_insert_with(|| CheckoutFailure::Incomplete(crate::format_error_chain(err)));
        }
        result
    }

    /// Check that the path still names the directory registered with the watcher.
    fn check_root(&self) -> Result<(), CheckoutError> {
        if Self::directory_identity(&self.paths.root) == Some(self.root_identity) {
            return Ok(());
        }
        Err(self.superseded(String::from("superseded: checkout root identity changed")))
    }

    /// Consume available events without waiting for a boundary.
    pub(super) fn check(&self, access: Option<Access<'_>>) -> Result<(), CheckoutError> {
        const EVENT_LIMIT: usize = 4096;
        super::campaign::interruption()?;
        if let Some(err) = self.failed.borrow().as_ref() {
            return Err(CheckoutError::Failure(err.clone()));
        }
        self.check_root()?;
        for _ in 0..EVENT_LIMIT {
            super::campaign::interruption()?;
            match self.events.try_recv() {
                Ok(event) => {
                    self.remember(self.observe(event, access, &[]))?;
                }
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => {
                    return self.remember(Err(CheckoutError::WatchDisconnected));
                }
            }
        }
        self.remember(Err(CheckoutError::WatchBacklogExceeded))
    }

    /// Wait for writes before this phase boundary to reach the event stream.
    pub(super) fn boundary(&self, access: Option<Access<'_>>) -> Result<(), CheckoutError> {
        self.check(access)?;
        // FSEvents may deliver the first marker before an earlier source write
        // within one notification batch. Creating a second marker only after the
        // first arrives puts it in a subsequent batch, still inside this window.
        if matches!(access, Some(Access::Write(_))) {
            self.remember(self.fence(FenceMode::SourceCheck(access)))?;
        }
        self.remember(self.fence(FenceMode::SourceCheck(access)))?;
        *self.confirmed_write.borrow_mut() = None;
        Ok(())
    }

    /// Wait for a unique marker in the same watched checkout.
    fn fence(&self, mode: FenceMode<'_>) -> Result<(), CheckoutError> {
        const ATTEMPTS: usize = 5;
        let mut markers = Vec::with_capacity(ATTEMPTS);
        for _ in 0..ATTEMPTS {
            self.check_root()?;
            let marker = match tempfile::NamedTempFile::new_in(self.markers.path()) {
                Ok(marker) => marker,
                Err(cause) => {
                    self.check_root()?;
                    return Err(CheckoutError::Io(cause));
                }
            };
            markers.push(marker);
            let deadline = Instant::now()
                .checked_add(Duration::from_secs(2))
                .ok_or(CheckoutError::WatchBoundaryDeadlineOverflow)?;
            if self.await_marker(mode, &markers, deadline)? {
                return Ok(());
            }
        }
        let phase = match mode {
            FenceMode::Registration => WatchBoundaryPhase::Registration,
            FenceMode::SourceCheck(_) => WatchBoundaryPhase::SourceCheck,
        };
        Err(CheckoutError::WatchBoundaryNoMarker { phase })
    }

    /// Drain all delivered events while waiting for one distinct marker.
    fn await_marker(
        &self,
        mode: FenceMode<'_>,
        markers: &[tempfile::NamedTempFile],
        deadline: Instant,
    ) -> Result<bool, CheckoutError> {
        const QUEUED_EVENT_LIMIT: usize = 128;
        let mut remaining = QUEUED_EVENT_LIMIT;
        loop {
            super::campaign::interruption()?;
            if Instant::now() >= deadline {
                let Some(next) = remaining.checked_sub(1) else {
                    return Err(CheckoutError::WatchBoundaryBacklogExceeded);
                };
                remaining = next;
            }
            let event = match self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => return Ok(false),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(CheckoutError::WatchBoundaryDisconnected);
                }
            };
            match mode {
                FenceMode::Registration => {
                    // FSEvents may deliver writes from before registration. The source
                    // capture starts only after the first marker has been observed.
                    let delivered = event?;
                    if delivered.need_rescan() {
                        return Err(CheckoutError::WatchLostEvents);
                    }
                    if markers
                        .iter()
                        .any(|marker| delivered.paths.iter().any(|path| path == marker.path()))
                    {
                        return Ok(true);
                    }
                }
                FenceMode::SourceCheck(access) => {
                    if self.remember(self.observe(event, access, markers))? {
                        self.check(access)?;
                        return Ok(true);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(super) mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "fixture setup and expected responses must succeed"
    )]
    use super::{
        Access, AccessKind, AccessMode, CreateKind, Event, EventKind, FenceMode, InputPaths,
        ModifyKind, Path, Watch, fs, git, mpsc,
    };
    use crate::checkout::test_support::Fixture;
    use notify::event::{DataChange, Flag, MetadataKind, RemoveKind, RenameMode};
    use std::cell::{OnceCell, RefCell};
    use std::path::PathBuf;
    use std::slice::from_ref;
    use std::time::Instant;
    use std::{thread, time::Duration};

    /// Supply explicit event kinds to a watcher configured with explicit `InputPaths`.
    pub(in crate::checkout) fn stream_for_paths(
        paths: &InputPaths,
    ) -> (Watch, mpsc::Sender<notify::Result<Event>>) {
        let state = paths.root.join("target");
        fs::create_dir_all(&state).expect("target created");
        let (send, events) = mpsc::channel();
        let watch = Watch {
            _watcher: notify::recommended_watcher(|_| ()).expect("watcher"),
            events,
            markers: tempfile::tempdir_in(state).expect("markers"),
            paths: paths.clone(),
            root_identity: Watch::directory_identity(&paths.root).expect("fixture root"),
            files: RefCell::default(),
            source_tree: OnceCell::new(),
            confirmed_write: RefCell::default(),
            registered_after: super::FsClock::from_parts(0, 0, 0).expect("epoch zero clock"),
            failed: RefCell::default(),
        };
        (watch, send)
    }

    /// Return the directory where `Watch::fence` writes temporary boundary markers.
    pub(in crate::checkout) fn markers_dir(watch: &Watch) -> PathBuf {
        watch.markers.path().to_path_buf()
    }

    /// Supply explicit event kinds to the native watcher's queue.
    pub(super) fn stream(fixture: &Fixture) -> (Watch, mpsc::Sender<notify::Result<Event>>) {
        stream_for_paths(&fixture.paths)
    }

    /// Recording a source witness preserves its diagnostic and first cause.
    pub(super) fn source_violation(detail: &str) {
        use super::CheckoutFailure::{Incomplete, Superseded};
        let fixture = Fixture::create();
        let (watch, _send) = stream(&fixture);
        assert_eq!(
            watch.failure(detail.to_owned()),
            Incomplete(detail.to_owned())
        );
        assert!(matches!(
            watch.superseded(detail.to_owned()),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(observed)) if observed == detail
        ));
        assert_eq!(
            watch.failure(String::from("later diagnostic")),
            Superseded(detail.to_owned())
        );
        let later = format!("another source: {detail}");
        assert!(matches!(
            watch.superseded(later.clone()),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(observed)) if observed == later
        ));
        assert_eq!(watch.failure(later), Superseded(detail.to_owned()));
    }
    /// Distinguish file identity from a replacement at the same path.
    pub(super) fn identity(name: &str) {
        let fixture = Fixture::create();
        fixture.write(name, b"original");
        let (watch, send) = stream(&fixture);
        let path = fixture.paths.root.join(name);
        let snap = git::capture(&fixture.paths, |relative, meta| {
            watch.capture_file(relative, meta);
        })
        .expect("tree");
        watch.bind_tree(&snap).expect("bind snapshot");
        let created = Event::new(EventKind::Create(CreateKind::File)).add_path(path.clone());
        send.send(Ok(created.clone())).expect("send creation");
        watch.check(None).expect("retained native creation flag");
        fixture.write("replacement", b"original");
        fs::rename(fixture.paths.root.join("replacement"), &path).expect("replace inode");
        send.send(Ok(created)).expect("send replacement");
        assert!(matches!(
            watch.check(None).expect_err("replaced inode"),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(_))
        ));
    }
    /// The watch binds the captured working tree exactly once.
    pub(super) fn binding(name: &str) {
        let fixture = Fixture::create();
        fixture.write(name, b"initial");
        let first = super::git::capture(&fixture.paths, |_, _| ()).expect("initial capture");
        let other = super::GitTreeId::try_new("0".repeat(40)).expect("other canonical tree ID");
        let (watch, _send) = stream(&fixture);
        watch.bind_tree(&first).expect("initial tree");
        assert!(matches!(
            watch.bind_tree(&other).expect_err("tree rebound"),
            super::CheckoutError::SourceAlreadyCaptured { previous } if previous == first
        ));
    }
    /// Check native registration and deadline behavior using the real checkout.
    pub(super) fn startup(name: &str) {
        let fixture = Fixture::create();
        fixture.write(name, b"hello");
        let state = fixture.paths.root.join("target");
        fs::create_dir_all(&state).expect("target");
        let watch = Watch::start(&fixture.paths, &state).expect("native watch");
        let tree = git::capture(&fixture.paths, |path, metadata| {
            watch.capture_file(path, metadata);
        })
        .expect("capture source before the first boundary");
        watch.bind_tree(&tree).expect("bind captured source");
        watch.boundary(None).expect("native marker");
        drop(watch);
        assert!(
            Watch::start(&fixture.paths, &fixture.paths.root.join(name))
                .err()
                .is_some()
        );
        let target = fixture.paths.root.join("target");
        let nested_target = fixture.paths.root.join("xtask/target");
        let nested_targets = [nested_target.clone()];
        let marker_dir = target.join("watch-marker");
        let data = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        let artifact = target.join("debug").join(name);
        let nested_artifact = nested_target.join("debug").join(name);
        assert!(Watch::skip_target_data(
            &Event::new(data).add_path(artifact.clone()),
            &target,
            &nested_targets,
            &marker_dir,
        ));
        assert!(Watch::skip_target_data(
            &Event::new(data).add_path(nested_artifact),
            &target,
            &nested_targets,
            &marker_dir,
        ));
        assert!(!Watch::skip_target_data(
            &Event::new(data)
                .add_path(artifact.clone())
                .set_flag(Flag::Rescan),
            &target,
            &nested_targets,
            &marker_dir,
        ));
        assert!(!Watch::skip_target_data(
            &Event::new(EventKind::Create(CreateKind::File)).add_path(artifact),
            &target,
            &nested_targets,
            &marker_dir,
        ));
        assert!(!Watch::skip_target_data(
            &Event::new(data),
            &target,
            &nested_targets,
            &marker_dir,
        ));
        assert!(!Watch::skip_target_data(
            &Event::new(data).add_path(fixture.paths.root.join(name)),
            &target,
            &nested_targets,
            &marker_dir,
        ));
        assert!(!Watch::skip_target_data(
            &Event::new(data).add_path(marker_dir.join(name)),
            &target,
            &nested_targets,
            &marker_dir,
        ));

        // Nested Cargo package target/ (backed by xtask/Cargo.toml) is optional, while
        // a non-package src/target/ directory stays supervised.
        fixture.write(
            "xtask/Cargo.toml",
            b"[package]\nname='xtask'\nversion='0.0.0'\n",
        );
        let refreshed = super::super::InputPaths::resolve(
            &fixture.paths.root,
            &fixture.paths.root.join("target"),
            &[],
        )
        .expect("resolved nested package target");
        assert!(refreshed.optional(Path::new(&format!("xtask/target/debug/{name}"))));
        assert!(!refreshed.optional(Path::new(&format!("src/target/{name}.rs"))));
    }
    /// A fence must consume native events until its own marker arrives.
    pub(super) fn barrier(name: &str) {
        let fixture = Fixture::create();
        let (watch, send) = stream(&fixture);
        let event = Event::new(EventKind::Create(CreateKind::File))
            .add_path(fixture.paths.root.join("target").join(name));
        send.send(Ok(event)).expect("send another marker");
        let disconnect = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            drop(send);
        });
        assert!(matches!(
            watch.boundary(None).expect_err("missing marker"),
            super::CheckoutError::WatchBoundaryDisconnected
        ));
        assert!(matches!(
            watch
                .check(None)
                .expect_err("failed boundary remains terminal"),
            super::CheckoutError::Failure(super::CheckoutFailure::Incomplete(detail))
                if detail.contains("filesystem watcher boundary")
        ));
        disconnect.join().expect("sender disconnected");
        reordered(&fixture, name);
        // With a live queue, a pending foreign write must be reported before waiting.
        let (queue, sender) = stream(&fixture);
        sender
            .send(Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(fixture.paths.root.join(name))))
            .expect("write");
        assert!(matches!(
            queue.boundary(None).expect_err("foreign event"),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail.contains(name)
        ));
    }
    /// Find the next marker created by the consumer without assuming callback timing.
    fn new_marker(directory: &Path, earlier: &[PathBuf]) -> PathBuf {
        let began = Instant::now();
        loop {
            if let Some(path) = fs::read_dir(directory)
                .expect("marker directory")
                .map(|entry| entry.expect("marker").path())
                .find(|path| !earlier.contains(path))
            {
                return path;
            }
            assert!(
                began.elapsed() < Duration::from_secs(10),
                "supervisor did not request the next marker"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Reject inherited old clocks and the missing checkout root.
    fn moved_ancestor(
        watch: &Watch,
        rebuilt_directory: &Path,
        data: EventKind,
        metadata: EventKind,
    ) {
        let moved_directory = watch.paths.root.join("moved-directory");
        fs::rename(rebuilt_directory, &moved_directory).expect("move an existing ancestor");
        let moved_file = Path::new("moved-directory/nested/removed");
        assert!(!watch.retained_setup(moved_file, &watch.paths.root.join(moved_file), data));
        let moved_nested = Path::new("moved-directory/nested");
        for event in [EventKind::Create(CreateKind::Folder), metadata] {
            assert!(!watch.retained_setup(
                moved_nested,
                &watch.paths.root.join(moved_nested),
                event
            ));
        }
        let relocated_root = tempfile::tempdir().expect("relocated checkout location");
        let relocated = relocated_root.path().join("checkout");
        fs::rename(&watch.paths.root, &relocated).expect("move checkout root");
        let retained_root = watch.retained_setup(
            Path::new(""),
            &watch.paths.root,
            EventKind::Remove(RemoveKind::Folder),
        );
        fs::rename(&relocated, &watch.paths.root).expect("restore checkout root");
        assert!(!retained_root);
    }

    /// Overwriting a captured file in place advances its clock while leaving its parent historical.
    fn historical_rewrite(
        watch: &Watch,
        rebuilt: &Path,
        rebuilt_directory: &Path,
        data: EventKind,
    ) {
        use super::FsClock;
        use std::io::Write as _;

        assert!(FsClock::from_parts(1, 10, 999_999_999).is_some());
        assert!(FsClock::from_parts(1, 10, 1_000_000_000).is_none());
        assert!(FsClock::from_parts(1, -1, 0).is_none());
        assert!(FsClock::from_parts(1, 10, -1).is_none());
        assert!(watch.retained_setup(
            Path::new(""),
            &watch.paths.root,
            EventKind::Create(CreateKind::Folder),
        ));
        assert!(watch.retained_setup(
            Path::new("rebuilt-directory"),
            rebuilt_directory,
            EventKind::Create(CreateKind::Folder),
        ));
        assert!(!watch.retained_setup(Path::new("rebuilt-directory"), rebuilt_directory, data));

        let cutoff = &watch.registered_after;
        let rewrite_started = Instant::now();
        loop {
            fs::OpenOptions::new()
                .write(true)
                .open(rebuilt)
                .expect("open rebuilt file in place")
                .write_all(b"rebuilt")
                .expect("touch rebuilt file");
            let touched = fs::symlink_metadata(rebuilt).expect("rebuilt metadata");
            if !FsClock::sample(&touched)
                .expect("rebuilt clock")
                .predates(cutoff)
            {
                break;
            }
            assert!(
                rewrite_started.elapsed() < Duration::from_secs(2),
                "rebuilt file clock did not reach registration cutoff"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!watch.retained_setup(Path::new("rebuilt-config"), rebuilt, data));
    }

    /// An absent file still reveals a new deletion through its parent directory.
    pub(super) fn retained_removal() {
        use super::FsClock;

        let fixture = Fixture::create();
        let (mut watch, tx) = stream(&fixture);
        let source = "prior-config";
        let path = fixture.paths.root.join(source);
        let rebuilt = fixture.paths.root.join("rebuilt-config");
        let rebuilt_directory = fixture.paths.root.join("rebuilt-directory");
        fs::create_dir_all(rebuilt_directory.join("nested")).expect("pre-registration directory");
        fixture.write(source, b"old");
        let archive = tempfile::tempdir().expect("setup archive");
        fs::rename(&path, archive.path().join(source)).expect("rename before registration");
        fixture.write("rebuilt-config", b"rebuilt");
        let parent = fs::symlink_metadata(&fixture.paths.root).expect("source parent");
        let parent_clock = FsClock::sample(&parent).expect("source parent clock");
        watch.registered_after = FsClock::sample(&parent).expect("source parent clock");
        assert!(!watch.retained_setup(
            Path::new(source),
            &path,
            EventKind::Remove(RemoveKind::File)
        ));
        let stamp = tempfile::NamedTempFile::new_in(watch.markers.path()).expect("clock marker");
        let started = Instant::now();
        watch.registered_after = loop {
            let marker = stamp.as_file().metadata().expect("filesystem clock");
            let sampled = FsClock::sample(&marker).expect("marker clock");
            if parent_clock.predates(&sampled) {
                break sampled;
            }
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "filesystem clock did not advance"
            );
            thread::sleep(Duration::from_millis(5));
            fs::write(stamp.path(), b"clock").expect("advance marker clock");
        };
        let tree = git::capture(&fixture.paths, |relative, metadata| {
            watch.capture_file(relative, metadata);
        })
        .expect("capture after setup");
        watch.bind_tree(&tree).expect("bind captured tree");
        let notification = Event::new(EventKind::Remove(RemoveKind::File)).add_path(path.clone());
        tx.send(Ok(notification.clone()))
            .expect("old removal event");
        watch.check(None).expect("retained setup event");
        tx.send(Ok(
            Event::new(EventKind::Create(CreateKind::File)).add_path(path.clone())
        ))
        .expect("old creation event for a removed path");
        watch.check(None).expect("retained event after removal");
        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
        assert!(!watch.retained_setup(Path::new("rebuilt-config"), &rebuilt, rename));
        tx.send(Ok(
            Event::new(EventKind::Remove(RemoveKind::File)).add_path(rebuilt.clone())
        ))
        .expect("old removal event for a recreated path");
        watch.check(None).expect("retained event after recreation");
        tx.send(Ok(
            Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(rebuilt_directory.clone())
        ))
        .expect("old directory removal event");
        watch
            .check(None)
            .expect("retained directory event after recreation");
        let metadata = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
        tx.send(Ok(Event::new(metadata).add_path(path.clone())))
            .expect("old metadata event for a removed path");
        watch.check(None).expect("retained metadata after removal");
        let data = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        tx.send(Ok(Event::new(data).add_path(path.clone())))
            .expect("old data event for a removed path");
        watch.check(None).expect("retained data after removal");
        historical_rewrite(&watch, &rebuilt, &rebuilt_directory, data);
        for mode in [
            RenameMode::From,
            RenameMode::To,
            RenameMode::Both,
            RenameMode::Other,
        ] {
            assert!(!watch.retained_setup(
                Path::new(source),
                &path,
                EventKind::Modify(ModifyKind::Name(mode))
            ));
        }
        tx.send(Ok(Event::new(rename).add_path(path.clone())))
            .expect("retained rename from before registration");
        watch.check(None).expect("retained rename after removal");
        moved_ancestor(&watch, &rebuilt_directory, data, metadata);
        fixture.write(source, b"new");
        fs::rename(&path, archive.path().join("runtime")).expect("rename during run");
        assert!(!watch.retained_setup(Path::new(source), &path, metadata));
        assert!(!watch.retained_setup(Path::new(source), &path, data));
        assert!(!watch.retained_setup(Path::new(source), &path, notification.kind));
        tx.send(Ok(Event::new(rename).add_path(path)))
            .expect("current rename event");
        let err = watch.check(None).expect_err("new rename");
        assert!(matches!(
            err,
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail.contains(source)
        ));
    }

    /// A busy queue cannot keep an expired marker attempt alive.
    pub(super) fn expired_marker_backlog() {
        let fixture = Fixture::create();
        let (watch, tx) = stream(&fixture);
        let path = watch.markers.path().join("unrelated");
        let queued: usize = 256;
        for _ in 0..queued {
            tx.send(Ok(
                Event::new(EventKind::Create(CreateKind::File)).add_path(path.clone())
            ))
            .expect("enqueue optional event");
        }
        let marker = tempfile::NamedTempFile::new_in(watch.markers.path()).expect("unique marker");
        assert!(matches!(
            watch
                .await_marker(FenceMode::SourceCheck(None), &[marker], Instant::now())
                .expect_err("backlog exceeds the deadline drain"),
            super::CheckoutError::WatchBoundaryBacklogExceeded
        ));
    }

    /// A lost marker cannot be replaced by an unrelated notification, even after retry.
    pub(super) fn retry_marker(retries: usize, delayed_first: bool) {
        let fixture = Fixture::create();
        let (watch, tx) = stream(&fixture);
        let markers = watch.markers.path().to_owned();
        thread::scope(|scope| {
            let callbacks = scope.spawn(|| {
                let current = new_marker(&markers, &[]);
                let unrelated = markers.join("previous-fence");
                for kind in [
                    EventKind::Create(CreateKind::File),
                    EventKind::Modify(ModifyKind::Data(DataChange::Any)),
                    EventKind::Remove(RemoveKind::File),
                ] {
                    tx.send(Ok(Event::new(kind).add_path(unrelated.clone())))
                        .expect("previous fence notification");
                }
                let mut attempts = vec![current.clone()];
                for _ in 0..retries {
                    attempts.push(new_marker(&markers, &attempts));
                }
                let notification = if delayed_first {
                    current
                } else {
                    attempts.pop().expect("latest marker")
                };
                tx.send(Ok(
                    Event::new(EventKind::Create(CreateKind::File)).add_path(notification)
                ))
                .expect("notification for a marker owned by the current fence");
            });
            watch
                .boundary(None)
                .expect("the current marker reaches the barrier after retry");
            callbacks.join().expect("delivered second marker");
        });
    }

    /// The same callback batch delivers the first marker, then an already-completed source write.
    fn reordered(fixture: &Fixture, name: &str) {
        fixture.write(name, b"original");
        let source = fixture.paths.root.join(name);
        let identity = fs::symlink_metadata(&source).expect("original source identity");
        for path in [&source, &fixture.paths.root.join("foreign")] {
            let (watch, tx) = stream(fixture);
            watch.capture_file(Path::new(name), &identity);
            let markers = watch.markers.path().to_owned();
            thread::scope(|scope| {
                let callbacks = scope.spawn(|| {
                    let first = new_marker(&markers, &[]);
                    tx.send(Ok(
                        Event::new(EventKind::Create(CreateKind::File)).add_path(first.clone())
                    ))
                    .expect("first marker");
                    let second = new_marker(&markers, from_ref(&first));
                    tx.send(Ok(Event::new(EventKind::Modify(ModifyKind::Data(
                        DataChange::Content,
                    )))
                    .add_path(path.clone())))
                        .expect("delayed write");
                    tx.send(Ok(
                        Event::new(EventKind::Create(CreateKind::File)).add_path(second)
                    ))
                    .expect("next marker");
                });
                let drained = watch.boundary(Some(Access::Write(Path::new(name))));
                callbacks.join().expect("dispatch reordered batch");
                if path == &source {
                    drained.expect("authorized delayed write");
                    watch
                        .check(None)
                        .expect("checking phase starts after delivery");
                } else {
                    assert!(matches!(
                        drained.expect_err("foreign write during mutation"),
                        super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail.contains("foreign")
                    ));
                }
            });
        }
    }

    /// Accept observational events during verification only for the exact applied image.
    fn checking(fixture: &Fixture, name: &str, snap: &super::GitTreeId) {
        let rel = Path::new(name);
        let path = fixture.paths.root.join(rel);
        let (watch, send) = stream(fixture);
        watch.capture_file(rel, &fs::metadata(&path).expect("captured inode"));
        let manifest = fixture.paths.root.join("Cargo.toml");
        watch.capture_file(
            Path::new("Cargo.toml"),
            &fs::metadata(&manifest).expect("original manifest inode"),
        );
        watch.bind_tree(snap).expect("bind original snapshot");
        let metadata = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
        let data = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        fixture.write(name, b"applied");
        let checking = Some(Access::Checking(rel, b"applied"));
        for kind in [metadata, EventKind::Create(CreateKind::File)] {
            send.send(Ok(Event::new(kind).add_path(path.clone())))
                .expect("metadata on the applied file");
            watch
                .check(checking)
                .expect("read-only mutant kept its bytes");
        }
        send.send(Ok(Event::new(metadata).add_path(manifest)))
            .expect("other original input");
        watch
            .check(checking)
            .expect("other files still expect original contents");
        let (other, tx) = stream(fixture);
        other.capture_file(rel, &fs::metadata(&path).expect("current inode"));
        other.bind_tree(snap).expect("bind original tree");
        tx.send(Ok(Event::new(metadata).add_path(path.clone())))
            .expect("wrong current bytes");
        assert!(matches!(
            other
                .check(Some(Access::Checking(rel, b"incorrect")))
                .expect_err("changed mutant"),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail.contains(name)
        ));
        send.send(Ok(Event::new(data).add_path(path)))
            .expect("unowned write to mutant");
        assert!(matches!(
            watch.check(checking).expect_err("oracle cannot write"),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail.contains(name)
        ));
    }
    /// Even a folder notification must name a physical seed directory.
    fn seed_redirect(fixture: &Fixture, seed_dir: &Path, metadata: EventKind, name: &str) {
        use std::os::unix::fs::symlink;
        fs::remove_dir(seed_dir).expect("remove empty seed directory");
        symlink(fixture.paths.root.join("target"), seed_dir).expect("redirect seed directory");
        for kind in [EventKind::Create(CreateKind::Folder), metadata] {
            let (redirect, tx) = stream(fixture);
            tx.send(Ok(Event::new(kind).add_path(seed_dir.to_path_buf())))
                .expect("directory event");
            assert!(matches!(
                redirect.check(None).expect_err("redirected seed directory"),
                super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail.contains("proptest-regressions")
            ));
        }
        fs::remove_file(seed_dir).expect("remove redirect");
        fs::create_dir_all(seed_dir).expect("restore physical seed directory");
        let unrelated = seed_dir.join(name);
        fs::create_dir_all(&unrelated).expect("unregistered seed directory");
        let (watch, tx) = stream(fixture);
        tx.send(Ok(
            Event::new(EventKind::Create(CreateKind::Folder)).add_path(unrelated)
        ))
        .expect("unregistered directory event");
        assert!(matches!(
            watch.check(None).expect_err("unregistered seed directory"),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail.contains(name)
        ));
    }

    /// A delayed data notification can match a confirmed write only while its file stamp stays fixed.
    fn confirmed_notifications(fixture: &Fixture, name: &str, snap: &super::GitTreeId) {
        use std::time::SystemTime;
        let rel = Path::new(name);
        let path = fixture.paths.root.join(rel);
        let data = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        let (confirmed, reported) = stream(fixture);
        let original = fs::symlink_metadata(&path).expect("original source identity");
        confirmed.capture_file(rel, &original);
        confirmed
            .bind_tree(snap)
            .expect("bind confirmed source tree");
        confirmed.confirm_write(rel, &original);
        reported
            .send(Ok(Event::new(data).add_path(path.clone())))
            .expect("delayed authorized write");
        confirmed
            .check(None)
            .expect("duplicate event for the confirmed write");
        thread::scope(|scope| {
            let callback = scope.spawn(|| {
                let marker = new_marker(confirmed.markers.path(), &[]);
                reported
                    .send(Ok(
                        Event::new(EventKind::Create(CreateKind::File)).add_path(marker)
                    ))
                    .expect("boundary marker");
            });
            confirmed
                .boundary(None)
                .expect("close delayed write window");
            callback.join().expect("deliver boundary");
        });
        reported
            .send(Ok(Event::new(data).add_path(path.clone())))
            .expect("new same-byte write");
        confirmed
            .check(None)
            .expect_err("later data write is still unexpected");
        let (restamped, restamped_tx) = stream(fixture);
        restamped.capture_file(rel, &original);
        restamped
            .bind_tree(snap)
            .expect("bind restamped source tree");
        restamped.confirm_write(rel, &original);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open confirmed file")
            .set_modified(SystemTime::UNIX_EPOCH)
            .expect("alter file mtime without changing bytes or inode");
        restamped_tx
            .send(Ok(Event::new(data).add_path(path)))
            .expect("data event after file stamp changed");
        restamped
            .check(None)
            .expect_err("changed file stamp invalidates delayed write");
    }

    /// Exercise `confirm_write` directly through its dedicated unit and property suites.
    pub(super) fn confirm_write_contract(name: &str) {
        let fixture = Fixture::create();
        fixture.write(name, b"original");
        let snap = git::capture(&fixture.paths, |_, _| ()).expect("captured tree");
        confirmed_notifications(&fixture, name, &snap);
    }

    /// Startup ignores non-marker paths and defers trailing checks, while post-startup drains after the marker.
    pub(super) fn await_marker_boundaries() {
        let fixture = Fixture::create();
        let (startup_watch, startup_tx) = stream(&fixture);
        let marker =
            tempfile::NamedTempFile::new_in(startup_watch.markers.path()).expect("startup marker");
        startup_tx
            .send(Ok(Event::new(EventKind::Create(CreateKind::File))
                .add_path(startup_watch.markers.path().join("unrelated"))))
            .expect("unrelated startup event");
        assert!(
            !startup_watch
                .await_marker(FenceMode::Registration, from_ref(&marker), Instant::now())
                .expect("unrelated startup event")
        );
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(2))
            .expect("marker deadline");
        let foreign = fixture.paths.root.join("foreign");
        startup_tx
            .send(Ok(
                Event::new(EventKind::Create(CreateKind::File)).add_path(marker.path().to_owned())
            ))
            .expect("startup marker event");
        startup_tx
            .send(Ok(Event::new(EventKind::Modify(ModifyKind::Data(
                DataChange::Content,
            )))
            .add_path(foreign.clone())))
            .expect("trailing pre-registration write");
        assert!(
            startup_watch
                .await_marker(FenceMode::Registration, from_ref(&marker), deadline)
                .expect("startup marker reached")
        );
        let (active_watch, active_tx) = stream(&fixture);
        let active_marker =
            tempfile::NamedTempFile::new_in(active_watch.markers.path()).expect("active marker");
        active_tx
            .send(Ok(Event::new(EventKind::Create(CreateKind::File))
                .add_path(active_marker.path().to_owned())))
            .expect("active marker event");
        active_tx
            .send(Ok(Event::new(EventKind::Modify(ModifyKind::Data(
                DataChange::Content,
            )))
            .add_path(foreign)))
            .expect("trailing foreign write after marker");
        assert!(matches!(
            active_watch
                .await_marker(
                    FenceMode::SourceCheck(None),
                    from_ref(&active_marker),
                    deadline,
                )
                .expect_err("trailing foreign write must fail after marker"),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail.contains("foreign")
        ));
    }

    /// A directory moved into the old checkout path cannot inherit its watch.
    pub(super) fn replaced_root() {
        let fixture = Fixture::create();
        let (watch, _tx) = stream(&fixture);
        let sibling = tempfile::tempdir().expect("replacement checkout");
        let moved = sibling.path().join("original");
        fs::rename(&fixture.paths.root, &moved).expect("move original checkout");
        fs::create_dir_all(&fixture.paths.root).expect("replace checkout path");
        let observed = watch.check(None);
        fs::remove_dir(&fixture.paths.root).expect("remove replacement checkout");
        fs::rename(&moved, &fixture.paths.root).expect("restore original checkout");
        assert!(matches!(
            observed.expect_err("replaced root"),
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail.contains("root identity changed")
        ));
    }

    /// Too much queued work must prevent a check from granting permission.
    pub(super) fn check_backlog() {
        let fixture = Fixture::create();
        let (watch, tx) = stream(&fixture);
        let event = Event::new(EventKind::Create(CreateKind::File))
            .add_path(watch.markers.path().join("unrelated"));
        let queued: usize = 4097;
        for _ in 0..queued {
            tx.send(Ok(event.clone())).expect("queue optional event");
        }
        assert!(matches!(
            watch
                .check(None)
                .expect_err("backlog prevents qualification"),
            super::CheckoutError::WatchBacklogExceeded
        ));
        assert!(matches!(
            watch.check(None).expect_err("latched backlog failure"),
            super::CheckoutError::Failure(super::CheckoutFailure::Incomplete(detail))
                if detail.contains("event backlog exceeded check limit")
        ));
    }

    /// Read notifications may be pathless, but a possible write must be attributed.
    pub(super) fn pathless_notifications() {
        let fixture = Fixture::create();
        let (watch, tx) = stream(&fixture);
        tx.send(Ok(Event::new(EventKind::Access(AccessKind::Read))))
            .expect("pathless read");
        watch.check(None).expect("read does not alter inputs");
        tx.send(Ok(Event::new(EventKind::Modify(ModifyKind::Any))))
            .expect("pathless modification");
        assert!(matches!(
            watch
                .check(None)
                .expect_err("unattributed write prevents qualification"),
            super::CheckoutError::WatchEventWithoutPath
        ));
    }

    /// Scope filesystem notifications by operation, mutation phase and captured bytes.
    pub(super) fn events(name: &str) {
        let fixture = Fixture::create();
        fixture.write(name, b"original");
        let path = fixture.paths.root.join(name);
        let rel = Path::new(name);
        let data = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        let metadata = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
        let seed_dir = fixture.paths.root.join("proptest-regressions");
        fs::create_dir_all(&seed_dir).expect("seed directory");
        let (watch, send) = stream(&fixture);
        let snap = git::capture(&fixture.paths, |relative, meta| {
            watch.capture_file(relative, meta);
        })
        .expect("tree");
        watch.bind_tree(&snap).expect("bind snapshot");
        for kind in [
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Open(AccessMode::Read)),
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
            metadata,
        ] {
            send.send(Ok(Event::new(kind).add_path(path.clone())))
                .expect("read or metadata");
            watch.check(None).expect("unchanged");
        }
        for kind in [EventKind::Create(CreateKind::Folder), metadata] {
            send.send(Ok(Event::new(kind).add_path(seed_dir.clone())))
                .expect("seed directory");
            watch.check(None).expect("valid seed directory");
        }
        seed_redirect(&fixture, &seed_dir, metadata, name);
        for own in [
            data,
            EventKind::Create(CreateKind::File),
            metadata,
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
        ] {
            send.send(Ok(Event::new(own).add_path(path.clone())))
                .expect("owned write");
            watch
                .check(Some(Access::Write(rel)))
                .expect("authorized source effect");
        }
        for output in [
            ".git/HEAD",
            "target/debug/artifact",
            "proptest-regressions/lib.txt",
        ] {
            send.send(Ok(
                Event::new(data).add_path(fixture.paths.root.join(output))
            ))
            .expect("output");
            watch.check(None).expect("allowed output");
        }
        // A data write cannot be dismissed as a metadata-only event, even if the observed bytes coincide.
        let (same_bytes, changes) = stream(&fixture);
        same_bytes.bind_tree(&snap).expect("bind unchanged tree");
        changes
            .send(Ok(Event::new(data).add_path(path.clone())))
            .expect("unchanged-data write");
        let err = same_bytes.check(None).expect_err("unowned data write");
        assert!(matches!(
            err,
            super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail.contains(name)
        ));
        confirmed_notifications(&fixture, name, &snap);
        fixture.write(name, b"modified");
        send.send(Ok(Event::new(metadata).add_path(path.clone())))
            .expect("metadata");
        let first =
            if let super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) =
                watch.check(None).expect_err("new bytes")
            {
                Some(detail)
            } else {
                None
            }
            .expect("expected CheckoutFailure::Superseded");
        assert!(first.contains(name));
        let latched = watch.check(None).expect_err("latched");
        assert!(
            matches!(latched, super::CheckoutError::Failure(super::CheckoutFailure::Superseded(detail)) if detail == first)
        );
        unexpected_writes(&fixture, &path, rel, &seed_dir, data, metadata);
        checking(&fixture, name, &snap);
        rescan(&fixture);
    }

    /// Reject unexpected data, creation, metadata, and removal events across file and directory paths.
    fn unexpected_writes(
        fixture: &Fixture,
        path: &Path,
        rel: &Path,
        seed_dir: &Path,
        data: EventKind,
        metadata: EventKind,
    ) {
        for (kind, file, owned) in [
            (data, path.to_path_buf(), None),
            (data, seed_dir.to_path_buf(), None),
            (
                EventKind::Create(CreateKind::Folder),
                path.to_path_buf(),
                Some(Access::Write(rel)),
            ),
            (metadata, fixture.paths.root.join("unknown"), None),
            (
                EventKind::Remove(RemoveKind::File),
                path.to_path_buf(),
                Some(Access::Write(rel)),
            ),
            (
                EventKind::Create(CreateKind::File),
                path.to_path_buf(),
                None,
            ),
        ] {
            let (rejecting, tx) = stream(fixture);
            tx.send(Ok(Event::new(kind).add_path(file)))
                .expect("foreign event");
            assert!(matches!(
                rejecting.check(owned),
                Err(super::CheckoutError::Failure(
                    super::CheckoutFailure::Superseded(_)
                ))
            ));
        }
    }

    /// A kernel queue overflow invalidates the stream independently of file contents.
    fn rescan(fixture: &Fixture) {
        let (lost, tx) = stream(fixture);
        tx.send(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)))
            .expect("rescan");
        assert!(matches!(
            lost.check(None).expect_err("watcher lost events"),
            super::CheckoutError::WatchLostEvents
        ));
    }
}

#[cfg(test)]
mod tests {
    /// Public owner of these scenarios.
    mod watch {
        /// A source violation passes its own detail to the caller and latches the first witness.
        mod superseded {
            #[test]
            fn preserves_the_observation() {
                super::super::super::test_support::source_violation("unapproved write");
            }
        }

        /// Evidence for `start`.
        mod start {
            #![expect(
                clippy::expect_used,
                reason = "fixture setup and watch checks must fail the test immediately"
            )]
            use super::super::super::{Watch, fs, git};
            use crate::checkout::test_support::Fixture;
            use std::os::unix::fs::symlink;

            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::startup("file with spaces");
            }

            #[test]
            fn ignores_nested_self_loop_symlink() {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"pub fn check() {}\n");
                let nested = fixture.paths.root.join("nested");
                fs::create_dir_all(&nested).expect("nested directory");
                symlink("self_loop", nested.join("self_loop")).expect("nested symlink loop");

                let state = fixture.paths.root.join("target");
                fs::create_dir_all(&state).expect("target");
                let watch = Watch::start(&fixture.paths, &state)
                    .expect("watch ignores nested symlink loop");
                let tree = git::capture(&fixture.paths, |path, metadata| {
                    watch.capture_file(path, metadata);
                })
                .expect("capture source with symlink loop");
                watch.bind_tree(&tree).expect("bind captured tree");
                watch.boundary(None).expect("watch boundary");
            }

            #[test]
            fn ignores_writes_behind_external_directory_symlink() {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"pub fn check() {}\n");
                let outside = tempfile::tempdir().expect("external target directory");
                let external_dir = outside.path().canonicalize().expect("canonical external");
                symlink(&external_dir, fixture.paths.root.join("external_link"))
                    .expect("external directory symlink");

                let state = fixture.paths.root.join("target");
                fs::create_dir_all(&state).expect("target");
                let watch = Watch::start(&fixture.paths, &state)
                    .expect("watch ignores external directory symlink");
                let tree = git::capture(&fixture.paths, |path, metadata| {
                    watch.capture_file(path, metadata);
                })
                .expect("capture source with external symlink");
                watch.bind_tree(&tree).expect("bind captured tree");

                fs::write(external_dir.join("external.txt"), b"updated outside")
                    .expect("write inside external symlink target");
                watch
                    .boundary(None)
                    .expect("external symlink target write must not supersede watch");
                watch
                    .check(None)
                    .expect("watch stays healthy after external symlink target write");
            }
        }

        /// Evidence for `capture_file`.
        mod capture_file {
            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::identity("file with spaces");
            }
        }

        /// Evidence for `bind_tree`.
        mod bind_tree {
            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::binding("file with spaces");
            }
        }

        /// Evidence for `confirm_write`.
        mod confirm_write {
            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::confirm_write_contract("file with spaces");
            }
        }

        /// Evidence for `boundary`.
        mod boundary {
            /// Exercise the fixed boundary values.
            #[test]
            fn distinguishes_a_retained_removal_from_a_new_deletion() {
                super::super::super::test_support::retained_removal();
            }

            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::barrier("file with spaces");
            }
            #[test]
            fn fails_closed_when_a_marker_backlog_exceeds_its_budget() {
                super::super::super::test_support::expired_marker_backlog();
            }
            #[test]
            fn checks_marker_matching_and_post_marker_drains() {
                super::super::super::test_support::await_marker_boundaries();
            }

            #[test]
            fn retries_a_missing_marker_without_accepting_an_earlier_marker() {
                super::super::super::test_support::retry_marker(1, false);
                super::super::super::test_support::retry_marker(1, true);
                super::super::super::test_support::retry_marker(4, false);
            }
        }

        /// Evidence for `check`.
        mod check {
            #![expect(
                clippy::expect_used,
                reason = "fixture setup and watch checks must fail the test immediately"
            )]
            use super::super::super::{
                AccessKind, AccessMode, CheckoutError, CheckoutFailure, Event, EventKind, FsClock,
                Path, Watch, fs, git, mpsc,
            };
            use crate::checkout::test_support::Fixture;
            use std::cell::{OnceCell, RefCell};
            use std::io::Write as _;
            use std::thread;
            use std::time::{Duration, Instant};

            #[test]
            fn fails_closed_when_the_check_backlog_exceeds_its_budget() {
                super::super::super::test_support::check_backlog();
            }

            #[test]
            fn rejects_a_replaced_checkout_root() {
                super::super::super::test_support::replaced_root();
            }

            #[test]
            fn fails_closed_on_a_possible_write_without_a_path() {
                super::super::super::test_support::pathless_notifications();
            }

            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::events("file with spaces");
            }

            #[test]
            fn accepts_historical_close_write_only_when_inode_and_bytes_predate_watch() {
                let fixture = Fixture::create();
                let state = fixture.paths.root.join("target");
                fs::create_dir_all(&state).expect("target");
                let markers = tempfile::tempdir_in(&state).expect("markers");
                fixture.write("prior.txt", b"original");
                let path = fixture.paths.root.join("prior.txt");
                let parent = fs::symlink_metadata(&fixture.paths.root).expect("root metadata");
                let parent_clock = FsClock::sample(&parent).expect("root clock");
                let file_meta = fs::symlink_metadata(&path).expect("file metadata");
                let file_clock = FsClock::sample(&file_meta).expect("file clock");
                let stamp = tempfile::NamedTempFile::new_in(markers.path()).expect("clock marker");
                let started = Instant::now();
                let cutoff = loop {
                    let meta = stamp.as_file().metadata().expect("marker metadata");
                    let sampled = FsClock::sample(&meta).expect("marker clock");
                    if parent_clock.predates(&sampled) && file_clock.predates(&sampled) {
                        break sampled;
                    }
                    assert!(
                        started.elapsed() < Duration::from_secs(2),
                        "filesystem clock did not advance"
                    );
                    thread::sleep(Duration::from_millis(5));
                    fs::write(stamp.path(), b"tick").expect("advance marker clock");
                };

                let (tx, events) = mpsc::channel();
                let watch = Watch {
                    _watcher: notify::recommended_watcher(|_| ()).expect("watcher"),
                    events,
                    markers,
                    paths: fixture.paths.clone(),
                    root_identity: Watch::directory_identity(&fixture.paths.root)
                        .expect("fixture root"),
                    files: RefCell::default(),
                    source_tree: OnceCell::new(),
                    confirmed_write: RefCell::default(),
                    registered_after: cutoff,
                    failed: RefCell::default(),
                };
                let tree = git::capture(&fixture.paths, |rel, meta| {
                    watch.capture_file(rel, meta);
                })
                .expect("capture tree");
                watch.bind_tree(&tree).expect("bind tree");

                let close_write = EventKind::Access(AccessKind::Close(AccessMode::Write));
                tx.send(Ok(Event::new(close_write).add_path(path.clone())))
                    .expect("send historical close-write");
                watch
                    .check(None)
                    .expect("historical close-write on unchanged pre-watch inode must pass");

                let rewrite_started = Instant::now();
                let cutoff_ref = &watch.registered_after;
                loop {
                    fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&path)
                        .expect("reopen prior.txt")
                        .write_all(b"original")
                        .expect("rewrite identical bytes");
                    let touched = fs::symlink_metadata(&path).expect("touched metadata");
                    if !FsClock::sample(&touched)
                        .expect("touched clock")
                        .predates(cutoff_ref)
                    {
                        break;
                    }
                    assert!(
                        rewrite_started.elapsed() < Duration::from_secs(2),
                        "file clock did not reach registration cutoff"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                tx.send(Ok(Event::new(close_write).add_path(path)))
                    .expect("send post-watch close-write");
                let err = watch
                    .check(None)
                    .expect_err("post-registration close-write must supersede");
                assert!(matches!(
                    err,
                    CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                        if detail == format!("superseded: unexpected {close_write:?} at prior.txt")
                ));
            }

            #[test]
            fn rejects_historical_close_write_when_bytes_differ_from_tree() {
                let fixture = Fixture::create();
                let state = fixture.paths.root.join("target");
                fs::create_dir_all(&state).expect("target");
                let markers = tempfile::tempdir_in(&state).expect("markers");
                fixture.write("prior.txt", b"original");
                let path = fixture.paths.root.join("prior.txt");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture original tree");
                fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&path)
                    .expect("reopen prior.txt in place")
                    .write_all(b"modified")
                    .expect("modify prior.txt before registration");
                let parent = fs::symlink_metadata(&fixture.paths.root).expect("root metadata");
                let parent_clock = FsClock::sample(&parent).expect("root clock");
                let file_meta = fs::symlink_metadata(&path).expect("file metadata");
                let file_clock = FsClock::sample(&file_meta).expect("file clock");
                let stamp = tempfile::NamedTempFile::new_in(markers.path()).expect("clock marker");
                let started = Instant::now();
                let cutoff = loop {
                    let meta = stamp.as_file().metadata().expect("marker metadata");
                    let sampled = FsClock::sample(&meta).expect("marker clock");
                    if parent_clock.predates(&sampled) && file_clock.predates(&sampled) {
                        break sampled;
                    }
                    assert!(
                        started.elapsed() < Duration::from_secs(2),
                        "filesystem clock did not advance"
                    );
                    thread::sleep(Duration::from_millis(5));
                    fs::write(stamp.path(), b"tick").expect("advance marker clock");
                };

                let (tx, events) = mpsc::channel();
                let watch = Watch {
                    _watcher: notify::recommended_watcher(|_| ()).expect("watcher"),
                    events,
                    markers,
                    paths: fixture.paths.clone(),
                    root_identity: Watch::directory_identity(&fixture.paths.root)
                        .expect("fixture root"),
                    files: RefCell::default(),
                    source_tree: OnceCell::new(),
                    confirmed_write: RefCell::default(),
                    registered_after: cutoff,
                    failed: RefCell::default(),
                };
                watch.capture_file(Path::new("prior.txt"), &file_meta);
                watch.bind_tree(&tree).expect("bind original tree");

                let close_write = EventKind::Access(AccessKind::Close(AccessMode::Write));
                assert!(watch.retained_setup(Path::new("prior.txt"), &path, close_write));
                tx.send(Ok(Event::new(close_write).add_path(path)))
                    .expect("send historical close-write");
                let err = watch
                    .check(None)
                    .expect_err("historical close-write with stale bytes must supersede");
                assert!(matches!(
                    err,
                    CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                        if detail == format!("superseded: unexpected {close_write:?} at prior.txt")
                ));
            }
        }

        /// Latching results keeps `Ok` clean and preserves the first `Err` witness.
        mod remember {
            #![expect(
                clippy::expect_used,
                reason = "fixture error inputs must return Err from Watch::remember"
            )]
            use super::super::super::{CheckoutError, CheckoutFailure, FsClock, Watch};
            use crate::checkout::test_support::Fixture;
            use std::cell::{OnceCell, RefCell};
            use std::fs;
            use std::io;
            use std::sync::mpsc;
            use std::time::Duration;

            #[test]
            fn passes_ok_without_latching_and_latches_first_error_preserving_variants() {
                let fixture = Fixture::create();
                let state = fixture.paths.root.join("target");
                fs::create_dir_all(&state).expect("target dir");
                let (_send, events) = mpsc::channel();
                let watch = Watch {
                    _watcher: notify::recommended_watcher(|_| ()).expect("watcher"),
                    events,
                    markers: tempfile::tempdir_in(state).expect("markers"),
                    paths: fixture.paths.clone(),
                    root_identity: Watch::directory_identity(&fixture.paths.root).expect("root"),
                    files: RefCell::default(),
                    source_tree: OnceCell::new(),
                    confirmed_write: RefCell::default(),
                    registered_after: FsClock {
                        device: 0,
                        changed: Duration::ZERO,
                    },
                    failed: RefCell::default(),
                };
                assert!(matches!(watch.remember(Ok("ok")), Ok("ok")));
                assert_eq!(
                    watch.failure(String::from("still clean")),
                    CheckoutFailure::Incomplete(String::from("still clean"))
                );

                let first_err = watch
                    .remember::<()>(Err(CheckoutError::Io(io::Error::other("first failure"))))
                    .expect_err("first error returns Err");
                assert!(matches!(
                    first_err,
                    CheckoutError::Io(inner) if inner.to_string() == "first failure"
                ));
                assert_eq!(
                    watch.failure(String::from("fallback")),
                    CheckoutFailure::Incomplete(String::from("first failure"))
                );

                let second_err = watch
                    .remember::<()>(Err(CheckoutError::Interrupted))
                    .expect_err("second error returns Err");
                assert!(matches!(second_err, CheckoutError::Interrupted));
                assert_eq!(
                    watch.failure(String::from("fallback")),
                    CheckoutFailure::Incomplete(String::from("first failure"))
                );
            }
        }

        /// Recovering failure provenance preserves the first latched cause.
        mod failure {
            use super::super::super::CheckoutFailure;
            use crate::checkout::test_support::Fixture;

            #[test]
            fn returns_incomplete_when_unlatched_and_preserves_first_latched_cause() {
                let fixture = Fixture::create();
                let (watch, _send) = super::super::super::test_support::stream(&fixture);
                assert_eq!(
                    watch.failure(String::from("fresh detail")),
                    CheckoutFailure::Incomplete(String::from("fresh detail"))
                );
                let _superseded = watch.superseded(String::from("first cause"));
                assert_eq!(
                    watch.failure(String::from("later detail")),
                    CheckoutFailure::Superseded(String::from("first cause"))
                );
                assert_eq!(
                    watch.failure(String::from("third detail")),
                    CheckoutFailure::Superseded(String::from("first cause"))
                );
            }
        }

        /// Captured file identity checks require matching device, inode, and file or symlink kind.
        mod matches_captured_identity {
            #![expect(
                clippy::expect_used,
                reason = "fixture files and symlinks must initialize cleanly"
            )]
            use crate::checkout::test_support::Fixture;
            use std::fs;
            use std::os::unix::fs::symlink;
            use std::path::Path;

            #[test]
            fn accepts_captured_file_and_symlink_and_rejects_replacements_uncaptured_and_dir() {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                fixture.write("src/other.rs", b"pub fn other() {}\n");
                let link_path = fixture.paths.root.join("src/link.rs");
                symlink("lib.rs", &link_path).expect("create symlink");
                let dir_path = fixture.paths.root.join("src");

                let (watch, _send) = super::super::super::test_support::stream(&fixture);
                let lib_path = fixture.paths.root.join("src/lib.rs");
                let lib_meta = fs::symlink_metadata(&lib_path).expect("lib metadata");
                let link_meta = fs::symlink_metadata(&link_path).expect("link metadata");
                let dir_meta = fs::symlink_metadata(&dir_path).expect("dir metadata");
                let other_meta = fs::symlink_metadata(fixture.paths.root.join("src/other.rs"))
                    .expect("other metadata");

                watch.capture_file(Path::new("src/lib.rs"), &lib_meta);
                watch.capture_file(Path::new("src/link.rs"), &link_meta);
                watch.capture_file(Path::new("src"), &dir_meta);

                assert!(watch.matches_captured_identity(Path::new("src/lib.rs"), &lib_meta));
                assert!(watch.matches_captured_identity(Path::new("src/link.rs"), &link_meta));
                assert!(!watch.matches_captured_identity(Path::new("src"), &dir_meta));
                assert!(!watch.matches_captured_identity(Path::new("src/other.rs"), &other_meta));

                fs::create_dir_all(fixture.paths.root.join("target")).expect("target dir");
                let replacement = fixture.paths.root.join("target/replacement.rs");
                fs::write(&replacement, b"pub fn ok() {}\n").expect("write replacement");
                fs::rename(&replacement, &lib_path).expect("replace file inode");
                let replaced_meta = fs::symlink_metadata(&lib_path).expect("replaced metadata");
                assert!(!watch.matches_captured_identity(Path::new("src/lib.rs"), &replaced_meta));

                let link_replacement = fixture.paths.root.join("target/replacement_link.rs");
                symlink("lib.rs", &link_replacement).expect("create equal-target replacement link");
                fs::rename(&link_replacement, &link_path).expect("replace symlink inode");
                let replaced_link =
                    fs::symlink_metadata(&link_path).expect("replaced symlink metadata");
                assert!(!watch.matches_captured_identity(Path::new("src/link.rs"), &replaced_link));
            }
        }

        /// Observed identity checks exempt only newly created regular permitted seeds.
        mod permits_observed_identity {
            #![expect(
                clippy::expect_used,
                reason = "fixture files, symlinks, and seeds must initialize cleanly"
            )]
            use super::super::super::InputPaths;
            use crate::checkout::test_support::Fixture;
            use std::fs::{self, OpenOptions};
            use std::io::Write as _;
            use std::os::unix::fs::symlink;
            use std::path::{Path, PathBuf};

            #[test]
            fn permits_captured_identities_and_new_regular_seeds_only() {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                fixture.write("proptest-regressions/existing.txt", b"cc 1111\n");
                let existing_seed = PathBuf::from("proptest-regressions/existing.txt");
                let new_seed = PathBuf::from("proptest-regressions/new.txt");
                let symlink_seed = PathBuf::from("proptest-regressions/link.txt");
                let paths = InputPaths::resolve(
                    &fixture.paths.root,
                    Path::new("target"),
                    &[
                        existing_seed.clone(),
                        new_seed.clone(),
                        symlink_seed.clone(),
                    ],
                )
                .expect("resolve seed paths");
                let (watch, _send) = super::super::super::test_support::stream_for_paths(&paths);

                let lib_path = fixture.paths.root.join("src/lib.rs");
                let existing_path = fixture.paths.root.join(&existing_seed);
                let lib_meta = fs::symlink_metadata(&lib_path).expect("lib metadata");
                let existing_meta = fs::symlink_metadata(&existing_path).expect("seed metadata");
                watch.capture_file(Path::new("src/lib.rs"), &lib_meta);
                watch.capture_file(&existing_seed, &existing_meta);

                assert!(watch.permits_observed_identity(Path::new("src/lib.rs"), &lib_meta));

                // Pre-existing seed appended in-place retains its captured inode.
                OpenOptions::new()
                    .append(true)
                    .open(&existing_path)
                    .expect("open existing seed")
                    .write_all(b"cc 2222\n")
                    .expect("append existing seed");
                let appended_meta = fs::symlink_metadata(&existing_path).expect("appended meta");
                assert!(watch.permits_observed_identity(&existing_seed, &appended_meta));

                // Pre-existing seed replaced via atomic rename loses its captured inode.
                fs::create_dir_all(fixture.paths.root.join("target")).expect("target dir");
                let seed_swap = fixture.paths.root.join("target/seed_swap.txt");
                fs::write(&seed_swap, b"cc 1111\ncc 2222\n").expect("write replacement seed");
                fs::rename(&seed_swap, &existing_path).expect("swap existing seed inode");
                let swapped_seed_meta =
                    fs::symlink_metadata(&existing_path).expect("swapped seed meta");
                assert!(!watch.permits_observed_identity(&existing_seed, &swapped_seed_meta));

                // Newly created regular permitted seed is allowed, while symlink seed and non-seed are rejected.
                fixture.write("proptest-regressions/new.txt", b"cc 3333\n");
                let new_meta =
                    fs::symlink_metadata(fixture.paths.root.join(&new_seed)).expect("new seed");
                assert!(watch.permits_observed_identity(&new_seed, &new_meta));

                let symlink_seed_path = fixture.paths.root.join(&symlink_seed);
                symlink("new.txt", &symlink_seed_path).expect("create symlink seed");
                let symlink_seed_meta =
                    fs::symlink_metadata(&symlink_seed_path).expect("symlink seed meta");
                assert!(!watch.permits_observed_identity(&symlink_seed, &symlink_seed_meta));

                fixture.write("src/untracked.rs", b"pub fn extra() {}\n");
                let untracked_meta =
                    fs::symlink_metadata(fixture.paths.root.join("src/untracked.rs"))
                        .expect("untracked meta");
                assert!(
                    !watch
                        .permits_observed_identity(Path::new("src/untracked.rs"), &untracked_meta)
                );
            }
        }

        /// Recording classified failures preserves the first Superseded witness and promotes over Incomplete.
        mod record_failure {
            use super::super::super::{CheckoutError, CheckoutFailure};
            use crate::checkout::test_support::Fixture;

            #[test]
            fn promotes_superseded_over_incomplete_and_keeps_first_witness_within_class() {
                let fixture = Fixture::create();
                let (watch, _send) = super::super::super::test_support::stream(&fixture);
                let first_inc = CheckoutFailure::Incomplete(String::from("first incomplete"));
                let second_inc = CheckoutFailure::Incomplete(String::from("second incomplete"));
                let promoted = CheckoutFailure::Superseded(String::from("confirmed superseded"));
                let trailing_sup = CheckoutFailure::Superseded(String::from("later superseded"));
                assert!(matches!(
                    watch.record_failure(first_inc.clone()),
                    CheckoutError::Failure(observed) if observed == first_inc
                ));
                assert_eq!(watch.failure(String::from("fallback")), first_inc);
                assert!(matches!(
                    watch.record_failure(second_inc.clone()),
                    CheckoutError::Failure(observed) if observed == second_inc
                ));
                assert_eq!(watch.failure(String::from("fallback")), first_inc);
                assert!(matches!(
                    watch.record_failure(promoted.clone()),
                    CheckoutError::Failure(observed) if observed == promoted
                ));
                assert_eq!(watch.failure(String::from("fallback")), promoted);
                assert!(matches!(
                    watch.record_failure(trailing_sup.clone()),
                    CheckoutError::Failure(observed) if observed == trailing_sup
                ));
                assert_eq!(watch.failure(String::from("fallback")), promoted);

                let (fresh, _send_fresh) = super::super::super::test_support::stream(&fixture);
                let initial_sup = CheckoutFailure::Superseded(String::from("first superseded"));
                let trailing_inc = CheckoutFailure::Incomplete(String::from("later incomplete"));
                assert!(matches!(
                    fresh.record_failure(initial_sup.clone()),
                    CheckoutError::Failure(observed) if observed == initial_sup
                ));
                assert_eq!(fresh.failure(String::from("fallback")), initial_sup);
                assert!(matches!(
                    fresh.record_failure(trailing_inc.clone()),
                    CheckoutError::Failure(observed) if observed == trailing_inc
                ));
                assert_eq!(fresh.failure(String::from("fallback")), initial_sup);
            }
        }
    }

    /// Unit tests for `FileIdentity`.
    mod file_identity {
        mod from_metadata {
            #![expect(
                clippy::expect_used,
                reason = "temporary files must exist for metadata comparison"
            )]
            use super::super::super::FileIdentity;
            use std::fs;
            use std::os::unix::fs::MetadataExt as _;

            #[test]
            fn matches_same_file_and_distinguishes_distinct_files() {
                let dir = tempfile::tempdir().expect("tempdir");
                let first = dir.path().join("first.txt");
                let second = dir.path().join("second.txt");
                fs::write(&first, b"a").expect("write first");
                fs::write(&second, b"b").expect("write second");
                let first_meta = fs::metadata(&first).expect("first");
                let second_meta = fs::metadata(&second).expect("second");
                let first_id = FileIdentity::from_metadata(&first_meta);
                let repeat_id = FileIdentity::from_metadata(&fs::metadata(&first).expect("repeat"));
                let second_id = FileIdentity::from_metadata(&second_meta);
                assert_eq!(first_id.dev, first_meta.dev());
                assert_eq!(first_id.ino, first_meta.ino());
                assert_eq!(second_id.dev, second_meta.dev());
                assert_eq!(second_id.ino, second_meta.ino());
                assert_eq!(first_id, repeat_id);
                assert_ne!(first_id, second_id);
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    /// Public owner of these scenarios.
    mod watch {
        /// Vary the source diagnostic independently of its category.
        mod superseded {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
                #![proptest_config(cases(8))]
                #[test] fn preserves_the_observation(detail in ".{0,48}") {
                    super::super::super::test_support::source_violation(&detail);
                }
            }
        }

        /// Evidence for `start`.
        mod start {
            #![expect(
                clippy::expect_used,
                reason = "fixture setup and watch checks must fail the property test immediately"
            )]
            use super::super::super::{Watch, fs, git};
            use crate::checkout::test_support::{Fixture, cases};
            use std::os::unix::fs::symlink;

            proptest::proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn preserves_its_contract(name in "[a-k]{1,9}") {
                    super::super::super::test_support::startup(&name);
                }

                #[test]
                fn ignores_generated_symlink_loops_and_external_targets(
                    subdir in "[a-k]{1,6}",
                    link in "[a-k]{1,6}",
                ) {
                    let fixture = Fixture::create();
                    fixture.write("src/lib.rs", b"pub fn check() {}\n");
                    let nested = fixture.paths.root.join(&subdir);
                    fs::create_dir_all(&nested).expect("nested directory");
                    symlink(&link, nested.join(&link)).expect("nested symlink loop");

                    let outside = tempfile::tempdir().expect("external target directory");
                    let external_dir = outside.path().canonicalize().expect("canonical external");
                    symlink(&external_dir, fixture.paths.root.join(format!("ext_{link}")))
                        .expect("external directory symlink");

                    let state = fixture.paths.root.join("target");
                    fs::create_dir_all(&state).expect("target");
                    let watch = Watch::start(&fixture.paths, &state)
                        .expect("watch ignores generated symlinks");
                    let tree = git::capture(&fixture.paths, |path, metadata| {
                        watch.capture_file(path, metadata);
                    })
                    .expect("capture source with generated symlinks");
                    watch.bind_tree(&tree).expect("bind captured tree");
                    fs::write(external_dir.join(format!("{subdir}.txt")), b"outside write")
                        .expect("write inside external symlink target");
                    watch
                        .boundary(None)
                        .expect("external symlink target write must not supersede watch");
                    watch
                        .check(None)
                        .expect("watch stays healthy after external write");
                }
            }
        }

        /// Evidence for `capture_file`.
        mod capture_file {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::identity(&name); }
            }
        }

        /// Evidence for `bind_tree`.
        mod bind_tree {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::binding(&name); }
            }
        }

        /// Evidence for `confirm_write`.
        mod confirm_write {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::confirm_write_contract(&name); }
            }
        }

        /// Evidence for `boundary`.
        mod boundary {
            use crate::checkout::test_support::cases;
            use proptest::bool::ANY;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::barrier(&name); }
            }
            proptest::proptest! {
            #![proptest_config(cases(1))]
            #[test] fn preserves_retained_and_backlog_boundaries(_seed in ANY) {
                super::super::super::test_support::retained_removal();
                super::super::super::test_support::expired_marker_backlog();
                super::super::super::test_support::await_marker_boundaries();
            }
            }
        }

        /// Evidence for `check`.
        mod check {
            #![expect(
                clippy::expect_used,
                reason = "fixture setup and watch checks must fail the property test immediately"
            )]
            use super::super::super::{
                AccessKind, AccessMode, CheckoutError, CheckoutFailure, Event, EventKind, FsClock,
                Path, Watch, fs, git, mpsc,
            };
            use crate::checkout::test_support::{Fixture, cases};
            use proptest::bool::ANY;
            use std::cell::{OnceCell, RefCell};
            use std::io::Write as _;
            use std::thread;
            use std::time::{Duration, Instant};

            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::events(&name); }
            }
            proptest::proptest! {
            #![proptest_config(cases(1))]
            #[test] fn preserves_backlog_root_and_pathless_boundaries(_seed in ANY) {
                super::super::super::test_support::check_backlog();
                super::super::super::test_support::replaced_root();
                super::super::super::test_support::pathless_notifications();
            }
            }
            proptest::proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn accepts_generated_historical_close_write_only_when_unchanged(name in "[a-k]{1,8}") {
                    let fixture = Fixture::create();
                    let state = fixture.paths.root.join("target");
                    fs::create_dir_all(&state).expect("target");
                    let markers = tempfile::tempdir_in(&state).expect("markers");
                    fixture.write(&name, b"seed");
                    let path = fixture.paths.root.join(&name);
                    let parent = fs::symlink_metadata(&fixture.paths.root).expect("root metadata");
                    let parent_clock = FsClock::sample(&parent).expect("root clock");
                    let file_meta = fs::symlink_metadata(&path).expect("file metadata");
                    let file_clock = FsClock::sample(&file_meta).expect("file clock");
                    let stamp = tempfile::NamedTempFile::new_in(markers.path()).expect("marker");
                    let started = Instant::now();
                    let cutoff = loop {
                        let meta = stamp.as_file().metadata().expect("marker metadata");
                        let sampled = FsClock::sample(&meta).expect("marker clock");
                        if parent_clock.predates(&sampled) && file_clock.predates(&sampled) {
                            break sampled;
                        }
                        assert!(
                            started.elapsed() < Duration::from_secs(2),
                            "filesystem clock did not advance"
                        );
                        thread::sleep(Duration::from_millis(5));
                        fs::write(stamp.path(), b"tick").expect("advance marker clock");
                    };

                    let (tx, events) = mpsc::channel();
                    let watch = Watch {
                        _watcher: notify::recommended_watcher(|_| ()).expect("watcher"),
                        events,
                        markers,
                        paths: fixture.paths.clone(),
                        root_identity: Watch::directory_identity(&fixture.paths.root)
                            .expect("fixture root"),
                        files: RefCell::default(),
                        source_tree: OnceCell::new(),
                        confirmed_write: RefCell::default(),
                        registered_after: cutoff,
                        failed: RefCell::default(),
                    };
                    let tree = git::capture(&fixture.paths, |rel, meta| {
                        watch.capture_file(rel, meta);
                    })
                    .expect("capture tree");
                    watch.bind_tree(&tree).expect("bind tree");

                    let close_write = EventKind::Access(AccessKind::Close(AccessMode::Write));
                    tx.send(Ok(Event::new(close_write).add_path(path.clone())))
                        .expect("send historical close-write");
                    watch
                        .check(None)
                        .expect("historical close-write on unchanged inode must pass");

                    let stale_fixture = Fixture::create();
                    let stale_state = stale_fixture.paths.root.join("target");
                    fs::create_dir_all(&stale_state).expect("stale target");
                    let stale_markers = tempfile::tempdir_in(&stale_state).expect("stale markers");
                    stale_fixture.write(&name, b"seed");
                    let stale_path = stale_fixture.paths.root.join(&name);
                    let stale_tree = git::capture(&stale_fixture.paths, |_, _| ())
                        .expect("capture stale original tree");
                    fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&stale_path)
                        .expect("reopen stale file in place")
                        .write_all(b"changed")
                        .expect("modify stale file before watch");
                    let stale_parent =
                        fs::symlink_metadata(&stale_fixture.paths.root).expect("stale root");
                    let stale_parent_clock = FsClock::sample(&stale_parent).expect("stale clock");
                    let stale_file_meta =
                        fs::symlink_metadata(&stale_path).expect("stale file metadata");
                    let stale_file_clock =
                        FsClock::sample(&stale_file_meta).expect("stale file clock");
                    let stale_stamp =
                        tempfile::NamedTempFile::new_in(stale_markers.path()).expect("marker");
                    let stale_started = Instant::now();
                    let stale_cutoff = loop {
                        let meta = stale_stamp.as_file().metadata().expect("marker metadata");
                        let sampled = FsClock::sample(&meta).expect("marker clock");
                        if stale_parent_clock.predates(&sampled)
                            && stale_file_clock.predates(&sampled)
                        {
                            break sampled;
                        }
                        assert!(
                            stale_started.elapsed() < Duration::from_secs(2),
                            "filesystem clock did not advance"
                        );
                        thread::sleep(Duration::from_millis(5));
                        fs::write(stale_stamp.path(), b"tick").expect("advance marker clock");
                    };
                    let (stale_tx, stale_events) = mpsc::channel();
                    let stale_watch = Watch {
                        _watcher: notify::recommended_watcher(|_| ()).expect("watcher"),
                        events: stale_events,
                        markers: stale_markers,
                        paths: stale_fixture.paths.clone(),
                        root_identity: Watch::directory_identity(&stale_fixture.paths.root)
                            .expect("stale fixture root"),
                        files: RefCell::default(),
                        source_tree: OnceCell::new(),
                        confirmed_write: RefCell::default(),
                        registered_after: stale_cutoff,
                        failed: RefCell::default(),
                    };
                    stale_watch.capture_file(Path::new(&name), &stale_file_meta);
                    stale_watch.bind_tree(&stale_tree).expect("bind stale tree");
                    assert!(stale_watch.retained_setup(Path::new(&name), &stale_path, close_write));
                    stale_tx
                        .send(Ok(Event::new(close_write).add_path(stale_path)))
                        .expect("send stale historical close-write");
                    let stale_err = stale_watch
                        .check(None)
                        .expect_err("stale historical close-write must supersede");
                    assert!(matches!(
                        stale_err,
                        CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                            if detail == format!("superseded: unexpected {close_write:?} at {name}")
                    ));

                    let rewrite_started = Instant::now();
                    let cutoff_ref = &watch.registered_after;
                    loop {
                        fs::OpenOptions::new()
                            .write(true)
                            .truncate(true)
                            .open(&path)
                            .expect("reopen file")
                            .write_all(b"seed")
                            .expect("rewrite identical bytes");
                        let touched = fs::symlink_metadata(&path).expect("touched metadata");
                        if !FsClock::sample(&touched)
                            .expect("touched clock")
                            .predates(cutoff_ref)
                        {
                            break;
                        }
                        assert!(
                            rewrite_started.elapsed() < Duration::from_secs(2),
                            "file clock did not reach cutoff"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    tx.send(Ok(Event::new(close_write).add_path(path)))
                        .expect("send post-watch close-write");
                    let err = watch
                        .check(None)
                        .expect_err("post-watch close-write must supersede");
                    assert!(matches!(
                        err,
                        CheckoutError::Failure(CheckoutFailure::Superseded(detail))
                            if detail == format!("superseded: unexpected {close_write:?} at {name}")
                    ));
                }
            }
        }

        /// Remembering results passes `Ok` values through and latches only the first `Err`.
        mod remember {
            #![expect(
                clippy::expect_used,
                reason = "fixture error inputs must return Err from Watch::remember"
            )]
            use super::super::super::{CheckoutError, CheckoutFailure, FsClock, Watch};
            use crate::checkout::test_support::{Fixture, cases};
            use proptest::prelude::*;
            use std::cell::{OnceCell, RefCell};
            use std::fs;
            use std::io;
            use std::sync::mpsc;
            use std::time::Duration;

            proptest! {
                #![proptest_config(cases(8))]
                #[test]
                fn passes_ok_and_latches_only_the_first_error_preserving_details(
                    value in any::<u32>(),
                    first in "[a-z0-9 _:-]{1,24}",
                    second in "[a-z0-9 _:-]{1,24}",
                ) {
                    let fixture = Fixture::create();
                    let state = fixture.paths.root.join("target");
                    fs::create_dir_all(&state).expect("target dir");
                    let (_send, events) = mpsc::channel();
                    let watch = Watch {
                        _watcher: notify::recommended_watcher(|_| ()).expect("watcher"),
                        events,
                        markers: tempfile::tempdir_in(state).expect("markers"),
                        paths: fixture.paths.clone(),
                        root_identity: Watch::directory_identity(&fixture.paths.root).expect("root"),
                        files: RefCell::default(),
                        source_tree: OnceCell::new(),
                        confirmed_write: RefCell::default(),
                        registered_after: FsClock {
                            device: 0,
                            changed: Duration::ZERO,
                        },
                        failed: RefCell::default(),
                    };
                    prop_assert_eq!(watch.remember(Ok(value)).ok(), Some(value));
                    let first_err = watch
                        .remember::<u32>(Err(CheckoutError::Io(io::Error::other(first.clone()))))
                        .expect_err("first error");
                    let first_ok = matches!(
                        first_err,
                        CheckoutError::Io(inner) if inner.to_string() == first
                    );
                    prop_assert!(first_ok);
                    let second_err = watch
                        .remember::<u32>(Err(CheckoutError::Io(io::Error::other(second.clone()))))
                        .expect_err("second error");
                    let second_ok = matches!(
                        second_err,
                        CheckoutError::Io(inner) if inner.to_string() == second
                    );
                    prop_assert!(second_ok);
                    prop_assert_eq!(
                        watch.failure(String::from("ignored")),
                        CheckoutFailure::Incomplete(first)
                    );
                }
            }
        }

        /// Failure provenance returns fallback before latching and preserves the first witness after.
        mod failure {
            use super::super::super::CheckoutFailure;
            use crate::checkout::test_support::{Fixture, cases};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(cases(8))]
                #[test]
                fn preserves_first_latched_cause_across_subsequent_fallbacks(
                    first in "[a-z0-9 _:-]{1,24}",
                    second in "[a-z0-9 _:-]{1,24}",
                ) {
                    let fixture = Fixture::create();
                    let (watch, _send) = super::super::super::test_support::stream(&fixture);
                    prop_assert_eq!(
                        watch.failure(first.clone()),
                        CheckoutFailure::Incomplete(first.clone())
                    );
                    let _superseded = watch.superseded(first.clone());
                    prop_assert_eq!(
                        watch.failure(second.clone()),
                        CheckoutFailure::Superseded(first.clone())
                    );
                    prop_assert_eq!(
                        watch.failure(format!("{second}_again")),
                        CheckoutFailure::Superseded(first)
                    );
                }
            }
        }

        /// Captured identity matching holds for unchanged files and symlinks and rejects replacements or directories.
        mod matches_captured_identity {
            #![expect(
                clippy::expect_used,
                reason = "generated relative names create valid fixture files and symlinks"
            )]
            use crate::checkout::test_support::{Fixture, cases};
            use proptest::prelude::*;
            use std::fs;
            use std::os::unix::fs::symlink;
            use std::path::Path;

            proptest! {
                #![proptest_config(cases(8))]
                #[test]
                fn matches_only_unchanged_captured_files_and_symlinks(
                    stem in "[a-z]{2,8}",
                    body in "[a-z0-9 ]{1,16}",
                ) {
                    let fixture = Fixture::create();
                    let rel_file = format!("src/{stem}.rs");
                    let rel_link = format!("src/{stem}_link.rs");
                    let rel_other = format!("src/{stem}_other.rs");
                    fixture.write(&rel_file, body.as_bytes());
                    fixture.write(&rel_other, body.as_bytes());
                    let file_path = fixture.paths.root.join(&rel_file);
                    let link_path = fixture.paths.root.join(&rel_link);
                    symlink(format!("{stem}.rs"), &link_path).expect("create symlink");
                    let dir_path = fixture.paths.root.join("src");

                    let (watch, _send) = super::super::super::test_support::stream(&fixture);
                    let file_meta = fs::symlink_metadata(&file_path).expect("file metadata");
                    let link_meta = fs::symlink_metadata(&link_path).expect("link metadata");
                    let dir_meta = fs::symlink_metadata(&dir_path).expect("dir metadata");
                    let other_meta = fs::symlink_metadata(fixture.paths.root.join(&rel_other))
                        .expect("other metadata");

                    watch.capture_file(Path::new(&rel_file), &file_meta);
                    watch.capture_file(Path::new(&rel_link), &link_meta);
                    watch.capture_file(Path::new("src"), &dir_meta);

                    prop_assert!(watch.matches_captured_identity(Path::new(&rel_file), &file_meta));
                    prop_assert!(watch.matches_captured_identity(Path::new(&rel_link), &link_meta));
                    prop_assert!(!watch.matches_captured_identity(Path::new("src"), &dir_meta));
                    prop_assert!(
                        !watch.matches_captured_identity(Path::new(&rel_other), &other_meta)
                    );

                    fs::create_dir_all(fixture.paths.root.join("target")).expect("target dir");
                    let replacement = fixture.paths.root.join("target/replaced.rs");
                    fs::write(&replacement, body.as_bytes()).expect("write replacement");
                    fs::rename(&replacement, &file_path).expect("swap file inode");
                    let replaced_meta = fs::symlink_metadata(&file_path).expect("replaced meta");
                    prop_assert!(
                        !watch.matches_captured_identity(Path::new(&rel_file), &replaced_meta)
                    );

                    let link_replacement = fixture.paths.root.join("target/replaced_link.rs");
                    symlink(format!("{stem}.rs"), &link_replacement)
                        .expect("create replacement symlink");
                    fs::rename(&link_replacement, &link_path).expect("swap symlink inode");
                    let replaced_link =
                        fs::symlink_metadata(&link_path).expect("replaced symlink meta");
                    prop_assert!(
                        !watch.matches_captured_identity(Path::new(&rel_link), &replaced_link)
                    );
                }
            }
        }

        /// Observed identity policy permits unchanged captured items and newly created regular seeds.
        mod permits_observed_identity {
            #![expect(
                clippy::expect_used,
                reason = "generated relative names create valid fixture files and seeds"
            )]
            use super::super::super::InputPaths;
            use crate::checkout::test_support::{Fixture, cases};
            use proptest::prelude::*;
            use std::fs::{self, OpenOptions};
            use std::io::Write as _;
            use std::os::unix::fs::symlink;
            use std::path::{Path, PathBuf};

            proptest! {
                #![proptest_config(cases(8))]
                #[test]
                fn enforces_captured_identity_and_new_regular_seed_exemption(
                    stem in "[a-z]{2,8}",
                    token in "[a-z0-9]{1,12}",
                ) {
                    let fixture = Fixture::create();
                    let rel_file = format!("src/{stem}.rs");
                    let rel_untracked = format!("src/{stem}_extra.rs");
                    let existing_seed = PathBuf::from(format!("proptest-regressions/{stem}_old.txt"));
                    let new_seed = PathBuf::from(format!("proptest-regressions/{stem}_new.txt"));
                    let link_seed = PathBuf::from(format!("proptest-regressions/{stem}_link.txt"));
                    fixture.write(&rel_file, b"pub fn ok() {}\n");
                    fixture.write(
                        &format!("proptest-regressions/{stem}_old.txt"),
                        format!("cc {token}\n").as_bytes(),
                    );
                    let paths = InputPaths::resolve(
                        &fixture.paths.root,
                        Path::new("target"),
                        &[existing_seed.clone(), new_seed.clone(), link_seed.clone()],
                    )
                    .expect("resolve paths");
                    let (watch, _send) =
                        super::super::super::test_support::stream_for_paths(&paths);
                    let file_path = fixture.paths.root.join(&rel_file);
                    let existing_path = fixture.paths.root.join(&existing_seed);
                    let file_meta = fs::symlink_metadata(&file_path).expect("file meta");
                    let existing_meta =
                        fs::symlink_metadata(&existing_path).expect("existing seed meta");
                    watch.capture_file(Path::new(&rel_file), &file_meta);
                    watch.capture_file(&existing_seed, &existing_meta);

                    prop_assert!(watch.permits_observed_identity(Path::new(&rel_file), &file_meta));

                    OpenOptions::new()
                        .append(true)
                        .open(&existing_path)
                        .expect("open existing seed")
                        .write_all(b"cc more\n")
                        .expect("append existing seed");
                    let appended_meta =
                        fs::symlink_metadata(&existing_path).expect("appended meta");
                    prop_assert!(watch.permits_observed_identity(&existing_seed, &appended_meta));

                    fs::create_dir_all(fixture.paths.root.join("target")).expect("target dir");
                    let swap = fixture.paths.root.join("target/seed_swap.txt");
                    fs::write(&swap, format!("cc {token}\ncc more\n")).expect("write swap");
                    fs::rename(&swap, &existing_path).expect("swap existing seed");
                    let swapped_meta = fs::symlink_metadata(&existing_path).expect("swapped meta");
                    prop_assert!(!watch.permits_observed_identity(&existing_seed, &swapped_meta));

                    fixture.write(
                        &format!("proptest-regressions/{stem}_new.txt"),
                        format!("cc {token}\n").as_bytes(),
                    );
                    let new_meta = fs::symlink_metadata(fixture.paths.root.join(&new_seed))
                        .expect("new seed meta");
                    prop_assert!(watch.permits_observed_identity(&new_seed, &new_meta));

                    let link_seed_path = fixture.paths.root.join(&link_seed);
                    symlink(format!("{stem}_new.txt"), &link_seed_path)
                        .expect("create symlink seed");
                    let link_seed_meta =
                        fs::symlink_metadata(&link_seed_path).expect("symlink seed meta");
                    prop_assert!(!watch.permits_observed_identity(&link_seed, &link_seed_meta));

                    fixture.write(&rel_untracked, b"pub fn extra() {}\n");
                    let untracked_meta =
                        fs::symlink_metadata(fixture.paths.root.join(&rel_untracked))
                            .expect("untracked meta");
                    prop_assert!(!watch.permits_observed_identity(
                        Path::new(&rel_untracked),
                        &untracked_meta
                    ));
                }
            }
        }

        /// Recording classified failures returns each error, promotes Superseded over Incomplete,
        /// and keeps the first witness within each class.
        mod record_failure {
            use super::super::super::{CheckoutError, CheckoutFailure};
            use crate::checkout::test_support::{Fixture, cases};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(cases(8))]
                #[test]
                fn returns_each_failure_and_promotes_only_incomplete_to_superseded(
                    first_superseded in any::<bool>(),
                    second_superseded in any::<bool>(),
                    first in "[a-z0-9 _:-]{1,24}",
                    second in "[a-z0-9 _:-]{1,24}",
                ) {
                    let fixture = Fixture::create();
                    let (watch, _send) = super::super::super::test_support::stream(&fixture);
                    let initial = if first_superseded {
                        CheckoutFailure::Superseded(first)
                    } else {
                        CheckoutFailure::Incomplete(first)
                    };
                    let follow_up = if second_superseded {
                        CheckoutFailure::Superseded(second)
                    } else {
                        CheckoutFailure::Incomplete(second)
                    };
                    prop_assert!(matches!(
                        watch.record_failure(initial.clone()),
                        CheckoutError::Failure(observed) if observed == initial
                    ));
                    prop_assert_eq!(&watch.failure(String::from("fallback")), &initial);
                    prop_assert!(matches!(
                        watch.record_failure(follow_up.clone()),
                        CheckoutError::Failure(observed) if observed == follow_up
                    ));
                    let expected = if !first_superseded && second_superseded {
                        &follow_up
                    } else {
                        &initial
                    };
                    prop_assert_eq!(&watch.failure(String::from("fallback")), expected);
                }
            }
        }
    }

    /// Property tests for `FileIdentity`.
    mod file_identity {
        mod from_metadata {
            #![expect(
                clippy::expect_used,
                reason = "generated ASCII filenames create valid temporary files"
            )]
            use super::super::super::FileIdentity;
            use crate::checkout::test_support::cases;
            use proptest::prelude::*;
            use std::fs;
            use std::os::unix::fs::MetadataExt as _;

            proptest! {
                #![proptest_config(cases(16))]
                #[test]
                fn distinguishes_distinct_files_and_matches_same_file(
                    left in "[a-z]{1,8}",
                    right in "[a-z]{1,8}",
                ) {
                    let dir = tempfile::tempdir().expect("tempdir");
                    let first = dir.path().join(format!("{left}_1.txt"));
                    let second = dir.path().join(format!("{right}_2.txt"));
                    fs::write(&first, b"left").expect("write first");
                    fs::write(&second, b"right").expect("write second");
                    let first_meta = fs::metadata(&first).expect("first");
                    let second_meta = fs::metadata(&second).expect("second");
                    let first_id = FileIdentity::from_metadata(&first_meta);
                    let repeat_id = FileIdentity::from_metadata(&fs::metadata(&first).expect("repeat"));
                    let second_id = FileIdentity::from_metadata(&second_meta);
                    prop_assert_eq!(first_id.dev, first_meta.dev());
                    prop_assert_eq!(first_id.ino, first_meta.ino());
                    prop_assert_eq!(second_id.dev, second_meta.dev());
                    prop_assert_eq!(second_id.ino, second_meta.ino());
                    prop_assert_eq!(first_id, repeat_id);
                    prop_assert_ne!(first_id, second_id);
                }
            }
        }
    }
}
