//! Working-source identity and supervision for a single foreground invocation.
#![expect(
    clippy::pub_use,
    reason = "the callback and its socket key expose the private mutation protocol to the CLI"
)]
#![expect(
    clippy::question_mark_used,
    reason = "I/O failures propagate immediately to the foreground command"
)]
#![expect(
    clippy::single_call_fn,
    reason = "named adapter steps describe independent Git, filesystem and process operations"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "keep lifecycle transitions and related operations in execution order"
)]
#![expect(
    clippy::std_instead_of_alloc,
    clippy::std_instead_of_core,
    reason = "the native CLI adapter uses the standard library throughout"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "destructure borrowed Git and watcher values using Rust match ergonomics"
)]
#![expect(
    clippy::self_named_module_files,
    reason = "the checkout module follows the repository's named-file layout"
)]
mod campaign;
mod error;
mod git;
mod oid;
#[cfg(test)]
mod test_support;
mod watch;

use crate::SourceSubstitution;
use crate::mutation::MutantId;
use crate::workspace::SourcePath;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

pub use campaign::{LIFECYCLE_SOCKET, LifecyclePhase, lifecycle_callback};
pub(crate) use campaign::{TimedOutput, TimeoutBudget, arm_interrupts, run_bounded};
#[expect(
    clippy::module_name_repetitions,
    reason = "CheckoutError is the public module error type"
)]
pub use error::CheckoutError;
pub use error::{RecoveryOutcome, WatchBoundaryPhase};
pub use oid::{GitBlobId, GitBlobIdError, GitTreeId, GitTreeIdError};

/// Why the captured working source could not be attested.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[expect(
    clippy::module_name_repetitions,
    reason = "the driver imports the failure alongside other qualification stages"
)]
pub enum CheckoutFailure {
    /// RTI observed an unapproved write, source replacement, or final source difference.
    #[error("{0}")]
    Superseded(String),
    /// RTI could not complete source verification.
    #[error("{0}")]
    Incomplete(String),
}

/// Build a Git command scoped to this repository without optional index refreshes.
pub(crate) fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    // Git's repository-local environment (git rev-parse --local-env-vars)
    // can redirect -C, the index, object storage, or revision ancestry.
    for key in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CEILING_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(key);
    }
    command
        .args(["--no-replace-objects", "-C"])
        .arg(root)
        .env("GIT_OPTIONAL_LOCKS", "0");
    command
}

/// Byte-level difference recorded between the left and right Git comparison endpoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiffContent {
    /// File did not exist at the left endpoint and was added at the right endpoint.
    Added {
        /// File contents at the right endpoint.
        after: Vec<u8>,
    },
    /// File existed at the left endpoint and was deleted at the right endpoint.
    Deleted {
        /// File contents at the left endpoint.
        before: Vec<u8>,
    },
    /// File existed at both endpoints with differing contents or mode.
    Modified {
        /// File contents at the left endpoint.
        before: Vec<u8>,
        /// File contents at the right endpoint.
        after: Vec<u8>,
    },
}

impl DiffContent {
    /// Construct a valid difference from optional left and right endpoint bytes,
    /// returning `None` when both sides are absent.
    #[inline]
    #[must_use]
    pub fn try_new(before: Option<Vec<u8>>, after: Option<Vec<u8>>) -> Option<Self> {
        match (before, after) {
            (None, Some(right)) => Some(Self::Added { after: right }),
            (Some(left), None) => Some(Self::Deleted { before: left }),
            (Some(left), Some(right)) => Some(Self::Modified {
                before: left,
                after: right,
            }),
            (None, None) => None,
        }
    }

    /// File contents at the left endpoint, absent for additions.
    #[inline]
    #[must_use]
    pub fn before(&self) -> Option<&[u8]> {
        match self {
            Self::Added { after: _after } => None,
            Self::Deleted { before } => Some(before),
            Self::Modified {
                before,
                after: _after,
            } => Some(before),
        }
    }

    /// File contents at the right endpoint, absent for deletions.
    #[inline]
    #[must_use]
    pub fn after(&self) -> Option<&[u8]> {
        match self {
            Self::Deleted { before: _before } => None,
            Self::Added { after } => Some(after),
            Self::Modified {
                before: _before,
                after,
            } => Some(after),
        }
    }
}

/// A selected Git path and its contents on both sides and in the checkout.
#[derive(Debug)]
pub struct Change {
    /// Repository-relative changed path.
    pub path: PathBuf,
    /// Left and right endpoint contents (`Added`, `Deleted`, or `Modified`).
    pub content: DiffContent,
    /// Actual bytes captured from the executing checkout.
    pub working: Option<Vec<u8>>,
}

/// Pinned Git endpoints and the changed paths selected from them.
#[derive(Debug)]
pub struct Comparison<'checkout> {
    /// Indexed left endpoint tree.
    before_tree: git::TreeCache<'checkout>,
    /// Indexed right endpoint tree.
    after_tree: git::TreeCache<'checkout>,
    /// Indexed working tree when distinct from the right endpoint.
    working_tree: Option<git::TreeCache<'checkout>>,
    /// Memoized Git blob reader shared with the owning checkout.
    blobs: &'checkout git::BlobStore,
    /// Changed paths, including their working contents.
    changes: Vec<Change>,
}

impl Comparison<'_> {
    /// The immutable left commit or empty tree selected by Git.
    #[inline]
    pub(crate) fn left_endpoint(&self) -> &str {
        self.before_tree.oid()
    }

    /// Paths whose selected Git contents differ, in Git diff order.
    #[must_use]
    #[inline]
    pub fn changes(&self) -> &[Change] {
        &self.changes
    }

    /// Read a file at the left endpoint, including an owner absent from the diff.
    ///
    /// # Errors
    /// Fails on invalid paths, unsupported Git entries or unreadable objects.
    #[inline]
    pub fn before(&self, path: &Path) -> Result<Option<Vec<u8>>, CheckoutError> {
        self.before_tree.blob(self.blobs, path)
    }

    /// Read a file at the selected right endpoint. Missing files yield `None`.
    ///
    /// # Errors
    /// Fails on invalid paths, unsupported Git entries or unreadable objects.
    #[inline]
    pub fn after(&self, path: &Path) -> Result<Option<Vec<u8>>, CheckoutError> {
        self.after_tree.blob(self.blobs, path)
    }

    /// Read a file from the captured working tree, independent of later disk writes.
    ///
    /// # Errors
    /// Fails on invalid paths, unsupported Git entries or unreadable objects.
    #[inline]
    pub fn working(&self, path: &Path) -> Result<Option<Vec<u8>>, CheckoutError> {
        self.working_tree.as_ref().map_or_else(
            || self.after_tree.blob(self.blobs, path),
            |tree| tree.blob(self.blobs, path),
        )
    }
}

/// A mutation against byte offsets in the captured working source.
#[derive(Debug)]
pub struct Edit {
    /// Exact ID from the native mutation inventory.
    pub id: MutantId,
    /// Repository-relative path named by that inventory.
    pub path: SourcePath,
    /// Verified non-empty, non-trivial byte substitution at the edit span.
    pub substitution: Arc<SourceSubstitution>,
}

/// Resolve an existing Cargo cache, including a new suffix underneath a real directory.
fn target_directory(root: &Path, configured: &Path) -> Result<PathBuf, CheckoutError> {
    let requested = root.join(configured);
    let mut ancestor = requested.as_path();
    loop {
        match ancestor.symlink_metadata() {
            Ok(_) => break,
            Err(err) if matches!(err.kind(), ErrorKind::NotFound) => {
                ancestor = ancestor
                    .parent()
                    .ok_or(CheckoutError::CargoTargetNoAncestor)?;
            }
            Err(source) => {
                return Err(CheckoutError::CargoTargetResolve {
                    path: requested,
                    source,
                });
            }
        }
    }

    let suffix = requested.strip_prefix(ancestor)?;
    if suffix
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(CheckoutError::CargoTargetUnresolvedParent { path: requested });
    }
    let physical = ancestor
        .canonicalize()
        .map_err(|source| CheckoutError::CargoTargetResolve {
            path: ancestor.to_path_buf(),
            source,
        })?;
    if !physical.is_dir() {
        return Err(CheckoutError::CargoTargetAncestorNotDir { path: physical });
    }
    Ok(physical.join(suffix))
}

/// Defines the input/output boundary for a single checkout.
#[derive(Debug, Clone)]
struct InputPaths {
    /// Canonical Git working directory.
    root: PathBuf,
    /// Nested Cargo package target directories (`<pkg>/target`) for packages with a manifest.
    nested_targets: BTreeSet<PathBuf>,
    /// Exact regression paths belonging to selected Cargo packages.
    seeds: BTreeSet<PathBuf>,
}

impl InputPaths {
    /// Recognize permitted output and Git metadata paths.
    fn optional(&self, path: &Path) -> bool {
        path.starts_with(".git")
            || path.starts_with("target")
            || self.nested_targets.iter().any(|dir| path.starts_with(dir))
            || self.seeds.contains(path)
    }

    /// Validate paths before any directory becomes exempt from supervision.
    fn resolve(
        checkout_root: &Path,
        cargo_target: &Path,
        seeds: &[PathBuf],
    ) -> Result<Self, CheckoutError> {
        let root = git::root(checkout_root)?;
        let target = target_directory(&root, cargo_target)?;
        if root.starts_with(&target) {
            return Err(CheckoutError::CargoTargetDistinct);
        }
        if target
            .strip_prefix(&root)
            .is_ok_and(|local| !local.starts_with("target"))
        {
            return Err(CheckoutError::CheckoutTargetNotUnderTarget);
        }
        for seed in seeds {
            let direct = seed
                .extension()
                .is_some_and(|ext| ext == "proptest-regressions");
            if !seed
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
                || (!direct && seed.extension().is_none_or(|ext| ext != "txt"))
            {
                return Err(CheckoutError::UnexpectedSeedPath { path: seed.clone() });
            }
            for parent in seed.ancestors().skip(1) {
                match root.join(parent).symlink_metadata() {
                    Ok(metadata) if metadata.is_dir() => (),
                    Err(err) if err.kind() == ErrorKind::NotFound => (),
                    Ok(_) => {
                        return Err(CheckoutError::SeedParentNotDir {
                            path: parent.to_path_buf(),
                        });
                    }
                    Err(err) => return Err(CheckoutError::Io(err)),
                }
            }
            let location = if direct {
                let source = root.join(seed).with_extension("rs");
                if !source
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_file())
                {
                    return Err(CheckoutError::SeedMissingSource { path: seed.clone() });
                }
                seed.parent()
            } else {
                seed.ancestors()
                    .skip(1)
                    .find(|parent| {
                        parent
                            .file_name()
                            .is_some_and(|name| name == "proptest-regressions")
                    })
                    .and_then(Path::parent)
            }
            .ok_or(CheckoutError::InvalidSeedPath)?;
            if !root.join(location).is_dir()
                || !location
                    .ancestors()
                    .any(|directory| root.join(directory).join("Cargo.toml").is_file())
            {
                return Err(CheckoutError::SeedMissingManifest { path: seed.clone() });
            }
        }
        let nested_targets = git::nested_target_dirs(&root)?;
        Ok(Self {
            root,
            nested_targets,
            seeds: seeds.iter().cloned().collect(),
        })
    }
}

/// Resolve the checkout owning the current working directory.
///
/// # Errors
/// Fails when the working directory is outside a Git checkout or Git cannot resolve it.
#[inline]
pub fn root() -> Result<PathBuf, CheckoutError> {
    git::root(Path::new("."))
}

/// Holds a watching handle for the complete lifetime of the captured source.
#[derive(Debug)]
pub struct Checkout {
    /// Validated scope and allowed outputs.
    paths: InputPaths,
    /// Git tree containing original on-disk input bytes.
    tree: GitTreeId,
    /// Live watcher armed before capture.
    watch: watch::Watch,
    /// Memoized Git blob reader shared across comparisons and working lookups.
    blobs: git::BlobStore,
    /// Memoized working-tree index for repeated file lookups.
    cache: git::WorkingCache,
}

impl Checkout {
    /// Arm supervision at the Git root containing the given directory and capture the working tree.
    ///
    /// # Errors
    /// Fails if an input cannot be captured, an old mutation needs recovery, or supervision cannot start.
    #[inline]
    pub fn capture(root: &Path, target: &Path, seeds: &[PathBuf]) -> Result<Self, CheckoutError> {
        let checkout = Self::begin_capture(root, target, seeds)?;
        checkout.watch.boundary(None)?;
        Ok(checkout)
    }

    /// Preserve the observer verdict when the first source fence detects a save.
    pub(crate) fn capture_attested(
        root: &Path,
        target: &Path,
        seeds: &[PathBuf],
    ) -> Result<Self, CheckoutFailure> {
        let checkout = Self::begin_capture(root, target, seeds)
            .map_err(|err| CheckoutFailure::Incomplete(crate::format_error_chain(&err)))?;
        checkout
            .watch
            .boundary(None)
            .map_err(|err| checkout.watch.failure(crate::format_error_chain(&err)))?;
        Ok(checkout)
    }

    /// Read the working tree while the observer is already registered.
    fn begin_capture(root: &Path, target: &Path, seeds: &[PathBuf]) -> Result<Self, CheckoutError> {
        arm_interrupts()?;
        let paths = InputPaths::resolve(root, target, seeds)?;
        let mut state = paths.root.clone();
        for directory in ["target", "verus-mutants"] {
            state.push(directory);
            fs::create_dir_all(&state)?;
            if state.canonicalize()? != state {
                return Err(CheckoutError::MutationStateSymlink);
            }
        }
        if state.join("in-place-original.json").try_exists()? {
            return Err(CheckoutError::BackupRequiresRecovery { state });
        }
        let watch = watch::Watch::start(&paths, &state)?;
        let tree = git::capture(&paths, |path, meta| watch.capture_file(path, meta))?;
        watch.bind_tree(&tree)?;
        Ok(Self {
            paths,
            tree,
            watch,
            blobs: git::BlobStore::default(),
            cache: git::WorkingCache::default(),
        })
    }

    /// Return the canonical checkout being checked.
    #[must_use]
    #[inline]
    pub fn root(&self) -> &Path {
        &self.paths.root
    }
    /// Return the tree ID of the original working source.
    #[must_use]
    #[inline]
    pub const fn tree(&self) -> &GitTreeId {
        &self.tree
    }

    /// Read a repository-relative file from the immutable source captured for this run.
    pub(crate) fn working_file(&self, path: &Path) -> Result<Option<Vec<u8>>, CheckoutError> {
        Ok(self.working_blob(path)?.map(|(_, bytes)| bytes))
    }

    /// Return the stored blob ID and bytes pinned at capture.
    pub(crate) fn working_blob(
        &self,
        path: &Path,
    ) -> Result<Option<(GitBlobId, Vec<u8>)>, CheckoutError> {
        self.cache
            .identified_blob(self.root(), self.tree(), &self.blobs, path)
    }

    /// Resolve the requested Git comparison and return its changed paths.
    ///
    /// # Errors
    /// Fails on invalid or empty comparisons and unexpected input writes.
    #[inline]
    pub fn compare(&self, selector: Option<&str>) -> Result<Vec<Change>, CheckoutError> {
        Ok(self.comparison(selector)?.changes)
    }

    /// Resolve the immutable endpoints once for both changed paths and later owner lookups.
    ///
    /// # Errors
    /// Fails on invalid or empty comparisons and unexpected input writes.
    #[inline]
    pub fn comparison(&self, selector: Option<&str>) -> Result<Comparison<'_>, CheckoutError> {
        let comparison = git::compare(&self.paths, &self.tree, &self.blobs, selector)?;
        self.check()?;
        Ok(comparison)
    }

    /// Fail immediately on any queued unexpected source write.
    ///
    /// # Errors
    /// Returns the first unexpected source write, OS notification error or interruption.
    #[inline]
    pub fn check(&self) -> Result<(), CheckoutError> {
        self.watch.check(None)
    }

    /// Drain pending writes and verify the final inputs and recovery marker.
    ///
    /// # Errors
    /// Fails if a source write was unexpected, a seed was replaced, or a mutation backup remains.
    #[inline]
    pub fn finish(&self) -> Result<(), CheckoutError> {
        Ok(self.finish_attested()?)
    }

    /// Capture the current working tree while recording the first non-permitted identity change.
    fn capture_observed_inputs(&self) -> (Result<GitTreeId, CheckoutError>, Option<PathBuf>) {
        let mut replaced: Option<PathBuf> = None;
        let captured = git::capture(&self.paths, |path, meta| {
            if !self.watch.permits_observed_identity(path, meta) {
                let _recorded = replaced.get_or_insert_with(|| path.to_owned());
            }
        });
        (captured, replaced)
    }

    /// Combine tree validation and an observed identity change without downgrading
    /// a confirmed `Superseded` witness to `Incomplete`.
    pub(super) fn combine_observed_failure(
        validation: Result<(), CheckoutFailure>,
        replaced: Option<&Path>,
    ) -> Result<(), CheckoutFailure> {
        match (validation, replaced) {
            (Err(CheckoutFailure::Superseded(detail)), _) => {
                Err(CheckoutFailure::Superseded(detail))
            }
            (Ok(()) | Err(CheckoutFailure::Incomplete(_)), Some(path)) => {
                Err(CheckoutFailure::Superseded(format!(
                    "superseded: {} does not match its captured file identity",
                    path.display()
                )))
            }
            (Err(CheckoutFailure::Incomplete(detail)), None) => {
                Err(CheckoutFailure::Incomplete(detail))
            }
            (Ok(()), None) => Ok(()),
        }
    }

    /// Evaluate a working-tree capture alongside any non-permitted identity change.
    fn evaluate_observed_inputs(&self) -> Result<(), CheckoutFailure> {
        let (captured, replaced) = self.capture_observed_inputs();
        let validation = match captured {
            Ok(actual) => {
                if actual == self.tree {
                    Ok(())
                } else {
                    git::validate_outputs(&self.paths, &self.tree, &actual)
                }
            }
            Err(err) => Err(CheckoutFailure::Incomplete(crate::format_error_chain(&err))),
        };
        Self::combine_observed_failure(validation, replaced.as_deref())
    }

    /// Resolve a post-capture boundary result against an evaluated tree/identity check.
    ///
    /// Precedence: boundary `Superseded` > capture/identity `Superseded` > `Incomplete`.
    fn combine_boundary_and_observed(
        boundary: Result<(), CheckoutFailure>,
        observed: Result<(), CheckoutFailure>,
    ) -> Result<(), CheckoutFailure> {
        match (boundary, observed) {
            (Err(CheckoutFailure::Superseded(detail)), _)
            | (
                Ok(()) | Err(CheckoutFailure::Incomplete(_)),
                Err(CheckoutFailure::Superseded(detail)),
            ) => Err(CheckoutFailure::Superseded(detail)),
            (
                Err(CheckoutFailure::Incomplete(detail)),
                Ok(()) | Err(CheckoutFailure::Incomplete(_)),
            )
            | (Ok(()), Err(CheckoutFailure::Incomplete(detail))) => {
                Err(CheckoutFailure::Incomplete(detail))
            }
            (Ok(()), Ok(())) => Ok(()),
        }
    }

    /// Verify captured source inputs and drain the watcher after a supervised child stops.
    pub(super) fn attest_post_run(&self) -> Result<(), CheckoutError> {
        self.watch.check(None)?;
        let observed = self.evaluate_observed_inputs();
        let drained = self
            .watch
            .boundary(None)
            .map_err(|err| self.watch.failure(crate::format_error_chain(&err)));
        match Self::combine_boundary_and_observed(drained, observed) {
            Ok(()) => Ok(()),
            Err(failure) => Err(self.watch.record_failure(failure)),
        }
    }

    /// Drain pending writes and distinguish observed source changes from inconclusive checks.
    ///
    /// # Errors
    /// Returns the underlying attestation failure and any pending restoration record.
    #[inline]
    pub fn finish_attested(&self) -> Result<(), CheckoutFailure> {
        let boundary = || {
            self.watch
                .boundary(None)
                .map_err(|err| self.watch.failure(crate::format_error_chain(&err)))
        };
        let inputs = (|| {
            boundary()?;
            // `finish_attested` intentionally leaves `validate_outputs` and identity
            // checks unlatched in `self.watch` so callers can re-attest after
            // repairing a regression seed or checking a pending backup marker.
            let observed = self.evaluate_observed_inputs();
            Self::combine_boundary_and_observed(boundary(), observed)
        })();
        let backup = self
            .root()
            .join("target/verus-mutants/in-place-original.json");
        if backup
            .try_exists()
            .map_err(|err| CheckoutFailure::Incomplete(crate::format_error_chain(&err)))?
        {
            let mut reason = inputs.err().unwrap_or_else(|| {
                CheckoutFailure::Incomplete(String::from("incomplete restoration"))
            });
            let detail = match &mut reason {
                CheckoutFailure::Superseded(detail) | CheckoutFailure::Incomplete(detail) => detail,
            };
            *detail = format!("{detail}. Inspect {} before retrying.", backup.display());
            return Err(reason);
        }
        inputs
    }

    /// Run a command while supervising its declared in-place mutations.
    ///
    /// # Errors
    /// Fails if the process cannot run or any expected mutation transition cannot be confirmed.
    #[inline]
    pub fn run(&self, command: &mut Command, edits: &[Edit]) -> Result<Output, CheckoutError> {
        self.blobs.close();
        campaign::run(self, command, edits)
    }

    /// Run a non-mutating command under checkout supervision with idle and hard timeout limits.
    pub(crate) fn run_with_timeout(
        &self,
        command: &mut Command,
        budget: TimeoutBudget,
    ) -> Result<TimedOutput, CheckoutError> {
        self.blobs.close();
        campaign::run_with_timeout(self, command, budget)
    }
}

/// Confirm that each source rustc named for this baseline exists in the Git input tree.
///
/// # Errors
/// Fails if the executable has missing or ambiguous dep-info or references a source outside the captured input tree.
#[inline]
pub fn validate_test_inputs(
    root: &Path,
    tree: &GitTreeId,
    executable: &Path,
) -> Result<(), CheckoutError> {
    validate_rustc_inputs(
        root,
        tree,
        &executable.with_added_extension("d"),
        executable,
    )
}

/// Require a compiler-reported output rule whose source files all belong to the captured Git tree.
pub(crate) fn validate_rustc_inputs(
    root: &Path,
    tree: &GitTreeId,
    depfile: &Path,
    output: &Path,
) -> Result<(), CheckoutError> {
    let _blobs = validate_rustc_inputs_with_out_dirs(root, tree, depfile, output, &[])?;
    Ok(())
}

/// Split a single-line Cargo dep-info prerequisite list on unescaped spaces.
fn split_dep_names(names: &str) -> Vec<String> {
    use core::mem;

    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = names.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                if next == ' ' {
                    current.push(' ');
                } else {
                    current.push('\\');
                    current.push(next);
                }
            } else {
                current.push('\\');
            }
        } else if ch == ' ' {
            if !current.is_empty() {
                parts.push(mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Maximum symlink expansions permitted while resolving a single checkout input path.
const MAX_SYMLINK_HOPS: usize = 40;

/// Resolve `path` component-by-component, verifying every symlink encountered inside `root`
/// (outside `.git`) against `tree` (`120000` mode + exact link target) before expanding it.
///
/// When `follow_final` is `false`, symlinks in all parent components are validated and expanded,
/// and a final symlink component is validated in place without being expanded (allowing tracked
/// dangling or self-referential symlinks to be attested safely).
fn resolve_checked_path(
    root: &Path,
    tree: &GitTreeId,
    path: &Path,
    follow_final: bool,
) -> Result<PathBuf, CheckoutError> {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::path::Component;

    enum Step {
        CurDir,
        Normal(OsString),
        ParentDir,
        Prefix(OsString),
        RootDir,
    }

    let push_front_path = |queue: &mut VecDeque<Step>, source: &Path| {
        for step in source
            .components()
            .map(|comp| match comp {
                Component::RootDir => Step::RootDir,
                Component::Prefix(prefix) => Step::Prefix(prefix.as_os_str().to_os_string()),
                Component::CurDir => Step::CurDir,
                Component::ParentDir => Step::ParentDir,
                Component::Normal(part) => Step::Normal(part.to_os_string()),
            })
            .rev()
        {
            queue.push_front(step);
        }
    };

    let git_dir = root.join(".git");
    let snapshot = git::TreeCache::new(root, tree.as_inner().to_owned());
    let blobs = git::BlobStore::default();
    let mut cur = if path.is_absolute() {
        PathBuf::new()
    } else {
        root.to_path_buf()
    };
    let mut queue: VecDeque<Step> = VecDeque::new();
    push_front_path(&mut queue, path);
    let mut hops: usize = 0;

    while let Some(step) = queue.pop_front() {
        match step {
            Step::RootDir => cur = PathBuf::from("/"),
            Step::Prefix(prefix) => cur = PathBuf::from(prefix),
            Step::CurDir => {}
            Step::ParentDir => {
                let _popped = cur.pop();
            }
            Step::Normal(part) => {
                cur.push(&part);
                let meta = fs::symlink_metadata(&cur)?;
                if meta.file_type().is_symlink() {
                    if cur.starts_with(root) && !cur.starts_with(&git_dir) {
                        let rel = cur.strip_prefix(root)?;
                        if !snapshot.symlink_input_matches(&blobs, rel)? {
                            return Err(CheckoutError::TestInputUncapturedSymlink { path: cur });
                        }
                    }
                    if follow_final || !queue.is_empty() {
                        hops = hops.wrapping_add(1);
                        if hops > MAX_SYMLINK_HOPS {
                            return Err(CheckoutError::TestInputSymlinkDepth {
                                path: path.to_path_buf(),
                            });
                        }
                        let target = fs::read_link(&cur)?;
                        if target.is_absolute() {
                            cur = PathBuf::new();
                        } else {
                            let _popped = cur.pop();
                        }
                        push_front_path(&mut queue, &target);
                    }
                }
            }
        }
    }
    Ok(cur)
}

/// Validate a symlink entry inside `root` against `tree` (`120000` mode + exact link target),
/// validating every symlink in its ancestor chain and (when non-dangling) its full expansion chain.
pub(crate) fn validate_checkout_symlink(
    root: &Path,
    tree: &GitTreeId,
    symlink_path: &Path,
) -> Result<(String, String), CheckoutError> {
    let resolved_link = resolve_checked_path(root, tree, symlink_path, false)?;
    let rel_symlink = resolved_link.strip_prefix(root).map_err(|source| {
        CheckoutError::TestInputSymlinkOutsideCheckout {
            path: symlink_path.to_path_buf(),
            source,
        }
    })?;
    if fs::metadata(symlink_path).is_ok() {
        let _expanded = resolve_checked_path(root, tree, symlink_path, true)?;
    }
    let target = fs::read_link(&resolved_link)?;
    Ok((
        rel_symlink.to_string_lossy().into_owned(),
        target.to_string_lossy().into_owned(),
    ))
}

/// Validate a single file inside the checkout against `tree` and return its verified Git blob OID.
///
/// Every symlink traversed along `file` (including multi-hop chains behind tracked symlinks) inside
/// `root` must itself be captured in `tree` with its exact link target; uncaptured symlinks fail closed.
pub(crate) fn validate_checkout_file(
    root: &Path,
    tree: &GitTreeId,
    file: &Path,
) -> Result<(String, GitBlobId), CheckoutError> {
    let resolved = resolve_checked_path(root, tree, file, true)?;
    let canonical = resolved.canonicalize()?;
    let relative =
        canonical
            .strip_prefix(root)
            .map_err(|source| CheckoutError::TestInputOutsideCheckout {
                path: file.to_path_buf(),
                source,
            })?;
    let snapshot = git::TreeCache::new(root, tree.as_inner().to_owned());
    let blobs = git::BlobStore::default();
    let mut checked_dirs = HashSet::new();
    let Some(oid) = snapshot.regular_input_blob(&blobs, relative, &mut checked_dirs)? else {
        return Err(CheckoutError::TestInputAbsentOrChanged {
            path: file.to_path_buf(),
            tree: tree.clone(),
        });
    };
    Ok((relative.to_string_lossy().into_owned(), oid))
}

/// Compute the deterministic Git blob OID of an on-disk regular file (used for artifact output verification).
pub(crate) fn hash_file(root: &Path, file: &Path) -> Result<GitBlobId, CheckoutError> {
    git::hash_object(root, file)
}

/// Compute deterministic Git blob OIDs for multiple regular files in one batched Git invocation.
pub(crate) fn hash_files(root: &Path, files: &[PathBuf]) -> Result<Vec<GitBlobId>, CheckoutError> {
    git::hash_objects_batch(root, files)
}

/// Validate a compiler dep-info rule against the captured Git tree and attested build-script
/// `OUT_DIR` directories, returning the verified input path -> Git blob OID map.
pub(crate) fn validate_rustc_inputs_with_out_dirs(
    root: &Path,
    tree: &GitTreeId,
    depfile: &Path,
    output: &Path,
    allowed_out_dirs: &[PathBuf],
) -> Result<BTreeMap<String, GitBlobId>, CheckoutError> {
    // rustc and Cargo use the physical output path literally on the left, even when it contains spaces.
    let artifact = output.to_str().ok_or(CheckoutError::NonUtf8TestArtifact)?;
    let data = fs::read_to_string(depfile).map_err(|source| CheckoutError::DepfileRead {
        path: depfile.to_path_buf(),
        source,
    })?;
    let mut rules = data
        .lines()
        .filter_map(|line| line.strip_prefix(artifact)?.strip_prefix(": "));
    let names = rules
        .next()
        .filter(|list| !list.is_empty())
        .ok_or_else(|| CheckoutError::DepfileMissingRule {
            artifact: artifact.to_owned(),
        })?;
    if rules.next().is_some() {
        return Err(CheckoutError::DepfileAmbiguousRule {
            artifact: artifact.to_owned(),
        });
    }
    // Each prerequisite emitted by rustc also has an empty rule. Cargo's top-level binary `.d`
    // file emits a single `<bin>: <inputs>` line without empty rules.
    let empty_rules: Vec<_> = data
        .lines()
        .filter(|line| !line.starts_with("# env-dep:"))
        .filter_map(|line| line.strip_suffix(':'))
        .collect();
    let nonblank_lines = data.lines().filter(|line| !line.trim().is_empty()).count();
    let inputs: Vec<String> = if empty_rules.is_empty() && nonblank_lines == 1 {
        split_dep_names(names)
    } else if empty_rules.join(" ") == names {
        empty_rules
            .into_iter()
            .map(|entry| entry.replace("\\ ", " "))
            .collect()
    } else {
        return Err(CheckoutError::DepfileUnsupportedListing {
            artifact: artifact.to_owned(),
        });
    };
    let snapshot = git::TreeCache::new(root, tree.as_inner().to_owned());
    let blobs = git::BlobStore::default();
    let mut checked_dirs = HashSet::new();
    let mut verified = BTreeMap::new();
    for input in inputs {
        let file = root.join(input);
        let canonical = file.canonicalize()?;
        if let Some(out_dir) = allowed_out_dirs
            .iter()
            .find(|dir| canonical.starts_with(dir))
        {
            for ancestor in file.ancestors().take_while(|ancestor| *ancestor != out_dir) {
                if fs::symlink_metadata(ancestor)?.is_symlink() {
                    return Err(CheckoutError::GeneratedInputSymlink {
                        path: ancestor.to_path_buf(),
                    });
                }
            }
            let oid = git::hash_object(root, &canonical)?;
            let _prev = verified.insert(canonical.to_string_lossy().into_owned(), oid);
            continue;
        }
        let relative = canonical.strip_prefix(root).map_err(|source| {
            CheckoutError::TestInputOutsideCheckout {
                path: file.clone(),
                source,
            }
        })?;
        // rustc retains ../ in paths such as include_bytes!("../README.md").
        // Every traversed component must still refer to the physical checkout.
        for ancestor in file.ancestors().take_while(|ancestor| *ancestor != root) {
            if fs::symlink_metadata(ancestor)?.is_symlink() {
                return Err(CheckoutError::TestInputSymlink {
                    path: ancestor.to_path_buf(),
                });
            }
        }
        let Some(oid) = snapshot.regular_input_blob(&blobs, relative, &mut checked_dirs)? else {
            return Err(CheckoutError::TestInputAbsentOrChanged {
                path: file,
                tree: tree.clone(),
            });
        };
        let _prev = verified.insert(relative.to_string_lossy().into_owned(), oid);
    }
    Ok(verified)
}

#[cfg(test)]
mod tests {
    /// Preserve the underlying diagnostic for both failure kinds.
    mod checkout_failure {
        mod display {
            mod fmt {
                use crate::checkout::CheckoutFailure::{Incomplete, Superseded};
                use core::error::Error as _;
                #[test]
                fn forwards_the_detail() {
                    for failure in [Incomplete("source".into()), Superseded("source".into())] {
                        assert_eq!(failure.to_string(), "source");
                        assert!(failure.source().is_none());
                    }
                }
            }
        }
    }

    /// Immutable endpoint readers.
    mod comparison {
        /// Exercise `changes` at its Git endpoints.
        mod changes {
            use crate::checkout::test_support::endpoints;
            /// Read the committed and dirty owner independently.
            #[test]
            fn reads_the_pinned_source() {
                endpoints("owner");
            }
        }

        /// Exercise `before` at its Git endpoints.
        mod before {
            use crate::checkout::test_support::endpoints;
            /// Read the committed and dirty owner independently.
            #[test]
            fn reads_the_pinned_source() {
                endpoints("owner");
            }
        }

        /// Exercise `after` at its Git endpoints.
        mod after {
            use crate::checkout::test_support::endpoints;
            /// Read the committed and dirty owner independently.
            #[test]
            fn reads_the_pinned_source() {
                endpoints("owner");
            }
        }

        /// Exercise `working` at its Git endpoints.
        mod working {
            use crate::checkout::test_support::endpoints;
            /// Read the committed and dirty owner independently.
            #[test]
            fn reads_the_pinned_source() {
                endpoints("owner");
            }
        }

        /// Exercise `left_endpoint` at its Git endpoints.
        mod left_endpoint {
            use crate::checkout::test_support::endpoints;
            /// Read the committed and dirty owner independently.
            #[test]
            fn reads_the_pinned_source() {
                endpoints("owner");
            }
        }
    }

    /// Evidence for `root`.
    mod root {
        /// Exercise the fixed boundary values.
        #[test]
        fn enforces_its_contract() {
            super::super::test_support::current_directory("file with spaces");
        }
    }

    /// Public owner of these scenarios.
    mod checkout {
        /// Exercise `comparison` at its Git endpoints.
        mod comparison {
            use crate::checkout::test_support::endpoints;
            /// Read the committed and dirty owner independently.
            #[test]
            fn reads_the_pinned_source() {
                endpoints("owner");
            }
        }

        mod working_file {
            #[test]
            fn retains_original_uncommitted_bytes() {
                super::super::super::test_support::captured_file("model", b"captured\0bytes");
            }
        }

        mod working_blob {
            #[test]
            fn retains_captured_identity_and_bytes() {
                use crate::checkout::test_support::captured_blob;
                captured_blob("model", b"captured\0bytes");
            }
        }

        /// Evidence for `capture`.
        mod capture {
            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::capture_paths("file with spaces");
            }
        }

        /// Evidence for `root`.
        mod root {
            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::anchored("file with spaces");
            }
        }

        /// Evidence for `tree`.
        mod tree {
            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::tree("file with spaces");
            }
        }

        /// Evidence for `compare`.
        mod compare {
            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::compare("file with spaces");
            }
        }

        /// Evidence for `check`.
        mod check {
            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::foreign("file with spaces");
            }
        }

        /// Evidence for `finish`.
        mod finish {
            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::finish("file with spaces");
            }
        }

        /// Post-run attestation checks queued events, tree hashes, identities, and trailing fence.
        mod attest_post_run {
            #![expect(
                clippy::expect_used,
                reason = "fixture setup must succeed for attest_post_run checks"
            )]
            use crate::checkout::test_support::{
                Fixture, with_silent_watch, with_silent_watch_on_marker,
            };
            use crate::checkout::{CheckoutError, CheckoutFailure};
            use notify::event::{DataChange, ModifyKind};
            use notify::{Event, EventKind};
            use std::fs::{self, OpenOptions};
            use std::io::Write as _;
            use std::os::unix::fs::symlink;
            use std::path::PathBuf;
            use std::slice;

            #[test]
            fn enforces_seed_policy_for_new_appended_swapped_and_truncated_seeds() {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let existing_seed = PathBuf::from("proptest-regressions/existing.txt");
                let new_seed = PathBuf::from("proptest-regressions/new.txt");
                fixture.write("proptest-regressions/existing.txt", b"cc 1111\n");
                with_silent_watch(
                    &fixture,
                    &[existing_seed.clone(), new_seed],
                    |snapshot, _send| {
                        snapshot.attest_post_run().expect("unchanged tree passes");

                        fixture.write("proptest-regressions/new.txt", b"cc 2222\n");
                        snapshot.attest_post_run().expect("new seed passes");

                        let existing_path = fixture.paths.root.join(&existing_seed);
                        OpenOptions::new()
                            .append(true)
                            .open(&existing_path)
                            .expect("open existing seed")
                            .write_all(b"cc 3333\n")
                            .expect("append existing seed");
                        snapshot
                            .attest_post_run()
                            .expect("in-place append to existing seed passes");

                        fs::create_dir_all(fixture.paths.root.join("target")).expect("target dir");
                        let seed_swap = fixture.paths.root.join("target/seed_swap.txt");
                        fs::write(&seed_swap, b"cc 1111\ncc 3333\n")
                            .expect("write replacement seed");
                        fs::rename(&seed_swap, &existing_path).expect("swap existing seed inode");
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                if detail.contains("captured file identity")
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    },
                );

                let trunc_fixture = Fixture::create();
                trunc_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let trunc_seed = PathBuf::from("proptest-regressions/existing.txt");
                trunc_fixture.write("proptest-regressions/existing.txt", b"cc 1111\n");
                with_silent_watch(
                    &trunc_fixture,
                    slice::from_ref(&trunc_seed),
                    |snapshot, _send| {
                        OpenOptions::new()
                            .write(true)
                            .truncate(true)
                            .open(trunc_fixture.paths.root.join(&trunc_seed))
                            .expect("truncate seed")
                            .write_all(b"")
                            .expect("clear seed");
                        assert!(matches!(
                            snapshot.attest_post_run(),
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
            fn detects_content_edit_deletion_and_symlink_inode_swap() {
                let edit_fixture = Fixture::create();
                edit_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                with_silent_watch(&edit_fixture, &[], |snapshot, _send| {
                    edit_fixture.write("src/lib.rs", b"pub fn edited_ok() {}\n");
                    assert!(matches!(
                        snapshot.attest_post_run(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains("src/lib.rs")
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });

                let delete_fixture = Fixture::create();
                delete_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                with_silent_watch(&delete_fixture, &[], |snapshot, _send| {
                    fs::remove_file(delete_fixture.paths.root.join("src/lib.rs"))
                        .expect("delete file");
                    assert!(matches!(
                        snapshot.attest_post_run(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains("src/lib.rs")
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });

                let link_fixture = Fixture::create();
                link_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let link_path = link_fixture.paths.root.join("src/link.rs");
                symlink("lib.rs", &link_path).expect("create symlink");
                with_silent_watch(&link_fixture, &[], |snapshot, _send| {
                    fs::create_dir_all(link_fixture.paths.root.join("target")).expect("target dir");
                    let link_swap = link_fixture.paths.root.join("target/link_swap.rs");
                    symlink("lib.rs", &link_swap).expect("create swap symlink");
                    fs::rename(&link_swap, &link_path).expect("swap symlink inode");
                    assert!(matches!(
                        snapshot.attest_post_run(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains("captured file identity")
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });
            }

            #[test]
            fn drains_trailing_boundary_and_handles_capture_error_without_events() {
                let trail_fixture = Fixture::create();
                trail_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let trail_target = trail_fixture.paths.root.join("src/lib.rs");
                with_silent_watch_on_marker(
                    &trail_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 1 {
                            let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                ModifyKind::Data(DataChange::Content),
                            ))
                            .add_path(trail_target.clone())));
                        }
                    },
                    |snapshot, _send| {
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    },
                );

                let incomplete_fixture = Fixture::create();
                incomplete_fixture.write("z.rs", b"pub fn z() {}\n");
                incomplete_fixture.commit();
                with_silent_watch(&incomplete_fixture, &[], |snapshot, _send| {
                    let z_path = incomplete_fixture.paths.root.join("z.rs");
                    fs::remove_file(&z_path).expect("remove z.rs");
                    fs::create_dir_all(&z_path).expect("replace z.rs with dir");
                    assert!(matches!(
                        snapshot.attest_post_run(),
                        Err(CheckoutError::Failure(CheckoutFailure::Incomplete(_)))
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Incomplete(_)))
                    ));
                });
            }

            #[test]
            fn preserves_queued_boundary_and_replacement_superseded_over_capture_error() {
                let queued_fixture = Fixture::create();
                queued_fixture.write("z.rs", b"pub fn z() {}\n");
                queued_fixture.commit();
                with_silent_watch(&queued_fixture, &[], |snapshot, send| {
                    let z_path = queued_fixture.paths.root.join("z.rs");
                    fs::remove_file(&z_path).expect("remove z.rs");
                    fs::create_dir_all(&z_path).expect("replace z.rs with dir");
                    send.send(Ok(Event::new(EventKind::Modify(ModifyKind::Data(
                        DataChange::Content,
                    )))
                    .add_path(z_path)))
                        .expect("queue superseded event");
                    assert!(matches!(
                        snapshot.attest_post_run(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });

                let boundary_fixture = Fixture::create();
                boundary_fixture.write("z.rs", b"pub fn z() {}\n");
                boundary_fixture.commit();
                let boundary_target = boundary_fixture.paths.root.join("z.rs");
                with_silent_watch_on_marker(
                    &boundary_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 1 {
                            let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                ModifyKind::Data(DataChange::Content),
                            ))
                            .add_path(boundary_target.clone())));
                        }
                    },
                    |snapshot, _send| {
                        let z_path = boundary_fixture.paths.root.join("z.rs");
                        fs::remove_file(&z_path).expect("remove z.rs");
                        fs::create_dir_all(&z_path).expect("replace z.rs with dir");
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    },
                );

                let swapped_fixture = Fixture::create();
                swapped_fixture.write("a.rs", b"pub fn a() {}\n");
                swapped_fixture.write("z.rs", b"pub fn z() {}\n");
                swapped_fixture.commit();
                with_silent_watch(&swapped_fixture, &[], |snapshot, _send| {
                    fs::create_dir_all(swapped_fixture.paths.root.join("target"))
                        .expect("target dir");
                    let a_swap = swapped_fixture.paths.root.join("target/a_swap.rs");
                    fs::write(&a_swap, b"pub fn a() {}\n").expect("write a swap");
                    fs::rename(&a_swap, swapped_fixture.paths.root.join("a.rs")).expect("swap a");
                    let z_path = swapped_fixture.paths.root.join("z.rs");
                    fs::remove_file(&z_path).expect("remove z.rs");
                    fs::create_dir_all(&z_path).expect("replace z.rs with dir");
                    assert!(matches!(
                        snapshot.attest_post_run(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                            if detail.contains("a.rs")
                    ));
                    assert!(matches!(
                        snapshot.check(),
                        Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                    ));
                });
            }

            #[test]
            fn resolves_competing_boundary_and_observed_witnesses_before_latching() {
                // Silent swap of src/lib.rs + delayed marker event for src/other.rs -> boundary Superseded wins and latches.
                let race_fixture = Fixture::create();
                race_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                race_fixture.write("src/other.rs", b"pub fn other() {}\n");
                let other_target = race_fixture.paths.root.join("src/other.rs");
                with_silent_watch_on_marker(
                    &race_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 1 {
                            let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                ModifyKind::Data(DataChange::Content),
                            ))
                            .add_path(other_target.clone())));
                        }
                    },
                    |snapshot, _send| {
                        fs::create_dir_all(race_fixture.paths.root.join("target"))
                            .expect("target dir");
                        let swap = race_fixture.paths.root.join("target/lib_swap.rs");
                        fs::write(&swap, b"pub fn ok() {}\n").expect("write swap");
                        fs::rename(&swap, race_fixture.paths.root.join("src/lib.rs"))
                            .expect("swap lib.rs");
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                if detail.contains("other.rs")
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                if detail.contains("other.rs")
                        ));
                    },
                );

                // Silent swap of src/lib.rs + failed boundary (Incomplete) -> capture Superseded wins and upgrades latch.
                let win_fixture = Fixture::create();
                win_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                with_silent_watch_on_marker(
                    &win_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 1 {
                            let _sent = sender.send(Err(notify::Error::generic("boundary failed")));
                        }
                    },
                    |snapshot, _send| {
                        fs::create_dir_all(win_fixture.paths.root.join("target"))
                            .expect("target dir");
                        let swap = win_fixture.paths.root.join("target/win_swap.rs");
                        fs::write(&swap, b"pub fn ok() {}\n").expect("write swap");
                        fs::rename(&swap, win_fixture.paths.root.join("src/lib.rs"))
                            .expect("swap lib.rs");
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                if detail.contains("captured file identity")
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                if detail.contains("captured file identity")
                        ));
                    },
                );
            }
        }

        /// Combining validation and replacement outcomes preserves every Superseded witness.
        mod combine_observed_failure {
            use crate::checkout::{Checkout, CheckoutFailure};
            use std::path::Path;

            #[test]
            fn preserves_superseded_over_incomplete_and_reports_clean_ok() {
                assert_eq!(Checkout::combine_observed_failure(Ok(()), None), Ok(()));
                assert_eq!(
                    Checkout::combine_observed_failure(
                        Err(CheckoutFailure::Incomplete(String::from("git failed"))),
                        None,
                    ),
                    Err(CheckoutFailure::Incomplete(String::from("git failed")))
                );
                assert_eq!(
                    Checkout::combine_observed_failure(Ok(()), Some(Path::new("src/lib.rs"))),
                    Err(CheckoutFailure::Superseded(String::from(
                        "superseded: src/lib.rs does not match its captured file identity"
                    )))
                );
                assert_eq!(
                    Checkout::combine_observed_failure(
                        Err(CheckoutFailure::Incomplete(String::from("git failed"))),
                        Some(Path::new("src/lib.rs")),
                    ),
                    Err(CheckoutFailure::Superseded(String::from(
                        "superseded: src/lib.rs does not match its captured file identity"
                    )))
                );
                assert_eq!(
                    Checkout::combine_observed_failure(
                        Err(CheckoutFailure::Superseded(String::from(
                            "superseded: content"
                        ))),
                        None,
                    ),
                    Err(CheckoutFailure::Superseded(String::from(
                        "superseded: content"
                    )))
                );
                assert_eq!(
                    Checkout::combine_observed_failure(
                        Err(CheckoutFailure::Superseded(String::from(
                            "superseded: content"
                        ))),
                        Some(Path::new("src/other.rs")),
                    ),
                    Err(CheckoutFailure::Superseded(String::from(
                        "superseded: content"
                    )))
                );
            }
        }

        /// Final attestation carries the origin of its diagnostic.
        mod finish_attested {
            #![expect(
                clippy::expect_used,
                reason = "fixture files and symlinks must initialize cleanly for finish_attested checks"
            )]
            use crate::checkout::CheckoutFailure;
            use crate::checkout::test_support::{
                Fixture, with_silent_watch, with_silent_watch_on_marker,
            };
            use notify::event::{DataChange, ModifyKind};
            use notify::{Event, EventKind};
            use std::fs::{self, OpenOptions};
            use std::io::Write as _;
            use std::os::unix::fs::symlink;
            use std::path::PathBuf;

            #[test]
            fn distinguishes_the_observation() {
                super::super::super::test_support::attested("file with spaces");
            }

            #[test]
            fn detects_inode_symlink_content_deletion_and_enforces_seed_policy_without_os_events() {
                // 1. Unchanged tree -> Ok; unchanged-tree regular file swap & equal-target symlink swap -> Superseded.
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let link_path = fixture.paths.root.join("src/link.rs");
                symlink("lib.rs", &link_path).expect("create symlink");
                with_silent_watch(&fixture, &[], |snapshot, _send| {
                    snapshot
                        .finish_attested()
                        .expect("unchanged checkout must pass");
                    fs::create_dir_all(fixture.paths.root.join("target")).expect("target dir");
                    let replacement = fixture.paths.root.join("target/replacement.rs");
                    fs::write(&replacement, b"pub fn ok() {}\n").expect("write replacement");
                    fs::rename(&replacement, fixture.paths.root.join("src/lib.rs"))
                        .expect("swap file inode");
                    let err = snapshot
                        .finish_attested()
                        .expect_err("unchanged-tree same-byte file swap must fail");
                    assert!(matches!(
                        err,
                        CheckoutFailure::Superseded(detail)
                            if detail.contains("captured file identity")
                    ));
                });

                let link_fixture = Fixture::create();
                link_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let target_link = link_fixture.paths.root.join("src/link.rs");
                symlink("lib.rs", &target_link).expect("create symlink");
                with_silent_watch(&link_fixture, &[], |snapshot, _send| {
                    fs::create_dir_all(link_fixture.paths.root.join("target")).expect("target dir");
                    let link_swap = link_fixture.paths.root.join("target/link_swap.rs");
                    symlink("lib.rs", &link_swap).expect("create equal-target replacement link");
                    fs::rename(&link_swap, &target_link).expect("swap symlink inode");
                    let err = snapshot
                        .finish_attested()
                        .expect_err("equal-target symlink swap must fail");
                    assert!(matches!(
                        err,
                        CheckoutFailure::Superseded(detail)
                            if detail.contains("captured file identity")
                    ));
                });

                // 2. All four regression seed cases: new, in-place append, truncation, atomic swap.
                let seed_fixture = Fixture::create();
                seed_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let existing_seed = PathBuf::from("proptest-regressions/existing.txt");
                let new_seed = PathBuf::from("proptest-regressions/new.txt");
                seed_fixture.write("proptest-regressions/existing.txt", b"cc 1111\n");
                with_silent_watch(
                    &seed_fixture,
                    &[existing_seed.clone(), new_seed],
                    |snapshot, _send| {
                        seed_fixture.write("proptest-regressions/new.txt", b"cc 2222\n");
                        snapshot
                            .finish_attested()
                            .expect("newly created permitted seed must pass");

                        let existing_path = seed_fixture.paths.root.join(&existing_seed);
                        OpenOptions::new()
                            .append(true)
                            .open(&existing_path)
                            .expect("open existing seed")
                            .write_all(b"cc 3333\n")
                            .expect("append existing seed");
                        snapshot
                            .finish_attested()
                            .expect("in-place append to pre-existing seed must pass");

                        OpenOptions::new()
                            .write(true)
                            .truncate(true)
                            .open(&existing_path)
                            .expect("truncate existing seed")
                            .write_all(b"")
                            .expect("empty seed");
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Superseded(detail)) if detail.contains("existing.txt")
                        ));

                        fs::create_dir_all(seed_fixture.paths.root.join("target"))
                            .expect("target dir");
                        let seed_swap = seed_fixture.paths.root.join("target/seed_swap.txt");
                        fs::write(&seed_swap, b"cc 1111\ncc 4444\n")
                            .expect("write replacement seed");
                        fs::rename(&seed_swap, &existing_path).expect("swap existing seed inode");
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Superseded(detail))
                                if detail.contains("captured file identity")
                        ));
                    },
                );
            }

            #[test]
            fn detects_content_edit_deletion_and_capture_error_precedence_without_os_events() {
                // Content edit and deletion.
                let edit_fixture = Fixture::create();
                edit_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                with_silent_watch(&edit_fixture, &[], |snapshot, _send| {
                    edit_fixture.write("src/lib.rs", b"pub fn edited_ok() {}\n");
                    assert!(matches!(
                        snapshot.finish_attested(),
                        Err(CheckoutFailure::Superseded(detail)) if detail.contains("src/lib.rs")
                    ));
                    fs::remove_file(edit_fixture.paths.root.join("src/lib.rs"))
                        .expect("delete captured source file");
                    assert!(matches!(
                        snapshot.finish_attested(),
                        Err(CheckoutFailure::Superseded(detail)) if detail.contains("src/lib.rs")
                    ));
                });

                // Committed repo capture error: Incomplete without earlier replacement, Superseded with earlier replacement.
                let err_fixture = Fixture::create();
                err_fixture.write("a.rs", b"pub fn a() {}\n");
                err_fixture.write("z.rs", b"pub fn z() {}\n");
                err_fixture.commit();
                with_silent_watch(&err_fixture, &[], |snapshot, _send| {
                    let z_path = err_fixture.paths.root.join("z.rs");
                    fs::remove_file(&z_path).expect("remove z.rs");
                    fs::create_dir_all(&z_path).expect("replace z.rs with directory");
                    assert!(matches!(
                        snapshot.finish_attested(),
                        Err(CheckoutFailure::Incomplete(_))
                    ));

                    fs::create_dir_all(err_fixture.paths.root.join("target")).expect("target dir");
                    let a_swap = err_fixture.paths.root.join("target/a_swap.rs");
                    fs::write(&a_swap, b"pub fn a() {}\n").expect("write a swap");
                    fs::rename(&a_swap, err_fixture.paths.root.join("a.rs"))
                        .expect("swap a.rs inode before z.rs capture error");
                    assert!(matches!(
                        snapshot.finish_attested(),
                        Err(CheckoutFailure::Superseded(detail)) if detail.contains("a.rs")
                    ));
                });
            }

            #[test]
            fn pins_second_boundary_and_preserves_superseded_over_boundary_incomplete() {
                // Marker #2 emits Modify(Data) on an unchanged tree -> Superseded.
                let pin_fixture = Fixture::create();
                pin_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let pin_target = pin_fixture.paths.root.join("src/lib.rs");
                with_silent_watch_on_marker(
                    &pin_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 2 {
                            let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                ModifyKind::Data(DataChange::Content),
                            ))
                            .add_path(pin_target.clone())));
                        }
                    },
                    |snapshot, _send| {
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Superseded(detail)) if detail.contains("src/lib.rs")
                        ));
                    },
                );

                // Marker #2 delivers Superseded on other.rs while src/lib.rs was swapped -> boundary Superseded wins.
                let race_fixture = Fixture::create();
                race_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                race_fixture.write("src/other.rs", b"pub fn other() {}\n");
                let other_target = race_fixture.paths.root.join("src/other.rs");
                with_silent_watch_on_marker(
                    &race_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 2 {
                            let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                ModifyKind::Data(DataChange::Content),
                            ))
                            .add_path(other_target.clone())));
                        }
                    },
                    |snapshot, _send| {
                        fs::create_dir_all(race_fixture.paths.root.join("target"))
                            .expect("target dir");
                        let swap = race_fixture.paths.root.join("target/lib_swap.rs");
                        fs::write(&swap, b"pub fn ok() {}\n").expect("write swap");
                        fs::rename(&swap, race_fixture.paths.root.join("src/lib.rs"))
                            .expect("swap lib.rs");
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Superseded(detail)) if detail.contains("other.rs")
                        ));
                    },
                );

                // Marker #2 fails Incomplete on unchanged tree -> Incomplete.
                let inc_fixture = Fixture::create();
                inc_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                with_silent_watch_on_marker(
                    &inc_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 2 {
                            let _sent = sender.send(Err(notify::Error::generic("boundary failed")));
                        }
                    },
                    |snapshot, _send| {
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Incomplete(detail))
                                if detail.contains("boundary failed")
                        ));
                    },
                );

                // Marker #2 fails Incomplete while src/lib.rs was swapped -> capture Superseded wins.
                let win_fixture = Fixture::create();
                win_fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                with_silent_watch_on_marker(
                    &win_fixture,
                    &[],
                    move |marker_index, _marker, sender| {
                        if marker_index == 2 {
                            let _sent = sender.send(Err(notify::Error::generic("boundary failed")));
                        }
                    },
                    |snapshot, _send| {
                        fs::create_dir_all(win_fixture.paths.root.join("target"))
                            .expect("target dir");
                        let swap = win_fixture.paths.root.join("target/win_swap.rs");
                        fs::write(&swap, b"pub fn ok() {}\n").expect("write swap");
                        fs::rename(&swap, win_fixture.paths.root.join("src/lib.rs"))
                            .expect("swap lib.rs");
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Superseded(detail))
                                if detail.contains("captured file identity")
                        ));
                    },
                );
            }
        }

        /// Evidence for `run`.
        mod run {
            /// Exercise the fixed boundary values.
            #[test]
            fn enforces_its_contract() {
                super::super::super::test_support::command("file with spaces");
            }
        }

        mod run_with_timeout {
            #![expect(
                clippy::expect_used,
                reason = "timeout command fixtures must run cleanly"
            )]
            use crate::checkout::test_support::{Fixture, checkout};
            use crate::checkout::{
                CheckoutError, CheckoutFailure, TimedOutput, TimeoutBudget, git,
            };
            use std::path::Path;
            use std::process::Command;

            #[test]
            fn closes_blob_store_and_captures_stdout_on_normal_exit() {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let snapshot = checkout(&fixture);
                assert_eq!(
                    snapshot
                        .working_file(Path::new("src/lib.rs"))
                        .expect("prime blob store"),
                    Some(b"pub fn ok() {}\n".to_vec())
                );
                assert!(git::test_support::has_open_reader(&snapshot.blobs));
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "printf timeout-ok"]);
                let outcome = snapshot
                    .run_with_timeout(
                        &mut cmd,
                        TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                    )
                    .expect("run_with_timeout");
                assert!(!git::test_support::has_open_reader(&snapshot.blobs));
                assert!(matches!(
                    outcome,
                    TimedOutput::Exited(output)
                        if output.status.success() && output.stdout == b"timeout-ok"
                ));
            }

            #[test]
            fn terminates_on_idle_timeout_before_hard_deadline() {
                let fixture = Fixture::create();
                let snapshot = checkout(&fixture);
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "sleep 0.6"]);
                let outcome = snapshot
                    .run_with_timeout(
                        &mut cmd,
                        TimeoutBudget::try_new(80, 5_000).expect("valid budget"),
                    )
                    .expect("idle timeout returns TimedOut");
                assert!(matches!(
                    outcome,
                    TimedOutput::TimedOut(output) if output.stdout.is_empty()
                ));
            }

            #[test]
            fn terminates_on_hard_timeout_despite_periodic_output() {
                let fixture = Fixture::create();
                let snapshot = checkout(&fixture);
                let mut cmd = Command::new("/bin/sh");
                cmd.args([
                    "-c",
                    "i=0; while [ \"$i\" -lt 200 ]; do printf x; sleep 0.02; i=$((i + 1)); done",
                ]);
                let outcome = snapshot
                    .run_with_timeout(
                        &mut cmd,
                        TimeoutBudget::try_new(1_000, 1_000).expect("valid budget"),
                    )
                    .expect("hard timeout returns TimedOut");
                assert!(matches!(
                    outcome,
                    TimedOutput::TimedOut(output) if !output.stdout.is_empty()
                ));
            }

            #[test]
            fn detects_source_tampering_during_supervised_command() {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let snapshot = checkout(&fixture);
                let target_file = fixture.paths.root.join("src/lib.rs");
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "printf 'pub fn altered() {}\\n' > \"$1\"", "_"])
                    .arg(&target_file);
                let outcome = snapshot.run_with_timeout(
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
        }

        mod capture_attested {
            #![expect(
                clippy::expect_used,
                reason = "attested capture fixture must succeed in clean repository"
            )]
            use crate::checkout::test_support::Fixture;
            use crate::checkout::{Checkout, CheckoutFailure, git};
            use std::fs;
            use std::path::Path;

            #[test]
            fn captures_clean_checkout_matching_git_tree_and_bytes() {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"pub fn ok() {}\n");
                let expected_tree = git::capture(&fixture.paths, |_, _| ()).expect("expected tree");
                let target = fixture.paths.root.join("target");
                let attested =
                    Checkout::capture_attested(&fixture.paths.root, &target, &[]).expect("capture");
                assert_eq!(attested.root(), fixture.paths.root.as_path());
                assert_eq!(attested.tree(), &expected_tree);
                assert_eq!(
                    attested
                        .working_file(Path::new("src/lib.rs"))
                        .expect("working file"),
                    Some(b"pub fn ok() {}\n".to_vec())
                );
            }

            #[test]
            fn returns_incomplete_when_previous_backup_requires_recovery() {
                use std::path::PathBuf;
                use std::slice;

                let fixture = Fixture::create();
                let target = fixture.paths.root.join("target");
                let bad_seed = PathBuf::from("bad.rs");
                let seed_err = Checkout::capture_attested(
                    &fixture.paths.root,
                    &target,
                    slice::from_ref(&bad_seed),
                )
                .expect_err("invalid seed must fail capture");
                assert_eq!(
                    seed_err,
                    CheckoutFailure::Incomplete(String::from(
                        "unexpected regression seed path bad.rs"
                    ))
                );

                let state = fixture.paths.root.join("target/verus-mutants");
                fs::create_dir_all(&state).expect("mkdir state");
                fs::write(state.join("in-place-original.json"), b"{}").expect("backup file");
                let err = Checkout::capture_attested(&fixture.paths.root, &target, &[])
                    .expect_err("existing backup must fail capture");
                assert_eq!(
                    err,
                    CheckoutFailure::Incomplete(format!(
                        "previous mutation backup requires recovery at {}/in-place-original.json",
                        state.display()
                    ))
                );
            }

            #[test]
            fn returns_superseded_when_boundary_detects_root_replacement() {
                use crate::checkout::test_support::resolve_real_git;
                use crate::test_support::{plain_git, write_test_executable};
                use std::env;
                use std::process::Command;

                const PROBE: &str =
                    "checkout::test_support::assert_boundary_root_replacement_returns_superseded";

                let parent = tempfile::tempdir().expect("parent dir");
                let repo = parent.path().join("repo");
                let moved = parent.path().join("repo_moved");
                fs::create_dir_all(repo.join("src")).expect("mkdir repo");
                assert!(
                    plain_git()
                        .args(["init", "--quiet"])
                        .arg(&repo)
                        .status()
                        .expect("git init")
                        .success()
                );
                fs::write(repo.join("src/lib.rs"), b"pub fn ok() {}\n").expect("write lib");
                let canonical_repo = repo.canonicalize().expect("canonical repo");
                let shim_dir = tempfile::tempdir().expect("shim dir");
                let real_git = resolve_real_git();
                write_test_executable(
                    &shim_dir.path().join("git"),
                    "#!/bin/sh\nis_write_tree=0\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"write-tree\" ]; then\n    is_write_tree=1\n  fi\ndone\n\"$RTI_TEST_REAL_GIT\" \"$@\"\nstatus=$?\nif [ \"$is_write_tree\" -eq 1 ] && [ \"$status\" -eq 0 ]; then\n  mv \"$RTI_TEST_CAPTURE_ROOT\" \"$RTI_TEST_MOVED_ROOT\"\nfi\nexit \"$status\"\n",
                )
                .expect("write git shim");
                let mut paths = vec![shim_dir.path().to_path_buf()];
                let existing = env::var_os("PATH").expect("PATH must be set");
                paths.extend(env::split_paths(&existing));
                let joined_path = env::join_paths(paths).expect("join PATH");
                let out = Command::new(env::current_exe().expect("test binary"))
                    .args(["--exact", PROBE, "--ignored"])
                    .env("PATH", joined_path)
                    .env("RTI_TEST_REAL_GIT", &real_git)
                    .env("RTI_TEST_CAPTURE_ROOT", &canonical_repo)
                    .env("RTI_TEST_MOVED_ROOT", &moved)
                    .output()
                    .expect("run capture_attested probe");
                assert!(
                    out.status.success(),
                    "capture_attested probe failed:\nstdout: {}\nstderr: {}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr),
                );
                assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }
        }
    }

    /// Compiler-reported expansion inputs use the same physical source and byte checks.
    mod validate_rustc_inputs {
        /// Use an escaped path so a naïve split into words cannot identify the file.
        #[test]
        fn checks_the_exact_files_used_by_the_binary() {
            super::super::test_support::check_artifact("tracked input", b"");
        }
    }

    /// Evidence for `DiffContent`.
    mod diff_content {
        mod try_new {
            use super::super::super::DiffContent;

            #[test]
            fn rejects_empty_pair_and_classifies_added_deleted_modified() {
                assert_eq!(DiffContent::try_new(None, None), None);
                assert_eq!(
                    DiffContent::try_new(None, Some(b"new".to_vec())),
                    Some(DiffContent::Added {
                        after: b"new".to_vec(),
                    })
                );
                assert_eq!(
                    DiffContent::try_new(Some(b"old".to_vec()), None),
                    Some(DiffContent::Deleted {
                        before: b"old".to_vec(),
                    })
                );
                assert_eq!(
                    DiffContent::try_new(Some(b"old".to_vec()), Some(b"new".to_vec())),
                    Some(DiffContent::Modified {
                        before: b"old".to_vec(),
                        after: b"new".to_vec(),
                    })
                );
            }
        }

        mod before {
            use super::super::super::DiffContent;

            #[test]
            fn exposes_left_bytes_for_deleted_and_modified_only() {
                assert_eq!(
                    DiffContent::Added {
                        after: b"new".to_vec(),
                    }
                    .before(),
                    None
                );
                assert_eq!(
                    DiffContent::Deleted {
                        before: b"old".to_vec(),
                    }
                    .before(),
                    Some(b"old".as_slice())
                );
                assert_eq!(
                    DiffContent::Modified {
                        before: b"old".to_vec(),
                        after: b"new".to_vec(),
                    }
                    .before(),
                    Some(b"old".as_slice())
                );
            }
        }

        mod after {
            use super::super::super::DiffContent;

            #[test]
            fn exposes_right_bytes_for_added_and_modified_only() {
                assert_eq!(
                    DiffContent::Deleted {
                        before: b"old".to_vec(),
                    }
                    .after(),
                    None
                );
                assert_eq!(
                    DiffContent::Added {
                        after: b"new".to_vec(),
                    }
                    .after(),
                    Some(b"new".as_slice())
                );
                assert_eq!(
                    DiffContent::Modified {
                        before: b"old".to_vec(),
                        after: b"new".to_vec(),
                    }
                    .after(),
                    Some(b"new".as_slice())
                );
            }
        }
    }

    /// One zero-length file and a later uncaptured input exercise both boundaries.
    mod validate_test_inputs {
        /// Use an escaped path so a naïve split into words cannot identify the file.
        #[test]
        fn checks_the_exact_files_used_by_the_binary() {
            super::super::test_support::check_artifact("tracked input", b"");
        }
    }

    mod git_command {
        #![expect(
            clippy::expect_used,
            reason = "independent git init and git_command execution must succeed"
        )]
        use super::super::git_command;
        use crate::test_support::plain_git;
        use std::ffi::OsStr;

        #[test]
        fn strips_local_git_env_sets_flags_and_targets_supplied_root() {
            let dir = tempfile::tempdir().expect("tempdir");
            let init = plain_git()
                .args(["init", "-q"])
                .arg(dir.path())
                .status()
                .expect("plain git init");
            assert!(init.success());

            let mut cmd = git_command(dir.path());
            let args: Vec<&OsStr> = cmd.get_args().collect();
            assert_eq!(
                args,
                vec![
                    OsStr::new("--no-replace-objects"),
                    OsStr::new("-C"),
                    dir.path().as_os_str(),
                ]
            );
            let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
            for cleared in [
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                "GIT_CEILING_DIRECTORIES",
                "GIT_CONFIG",
                "GIT_CONFIG_PARAMETERS",
                "GIT_CONFIG_COUNT",
                "GIT_OBJECT_DIRECTORY",
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_IMPLICIT_WORK_TREE",
                "GIT_GRAFT_FILE",
                "GIT_INDEX_FILE",
                "GIT_NO_REPLACE_OBJECTS",
                "GIT_REPLACE_REF_BASE",
                "GIT_PREFIX",
                "GIT_SHALLOW_FILE",
                "GIT_COMMON_DIR",
            ] {
                assert!(
                    envs.contains(&(OsStr::new(cleared), None)),
                    "expected {cleared} to be removed"
                );
            }
            assert!(envs.contains(&(OsStr::new("GIT_OPTIONAL_LOCKS"), Some(OsStr::new("0")))));

            let output = cmd
                .args(["rev-parse", "--is-inside-work-tree"])
                .output()
                .expect("run git_command");
            assert!(output.status.success());
            assert_eq!(output.stdout, b"true\n");
        }
    }

    mod hash_file {
        #![expect(clippy::expect_used, reason = "hash_file fixture must hash cleanly")]
        use super::super::hash_file;
        use crate::checkout::test_support::Fixture;

        #[test]
        fn computes_exact_known_git_blob_digests() {
            let fixture = Fixture::create();
            fixture.write("empty.txt", b"");
            fixture.write("hello.txt", b"hello\n");
            let empty_oid = hash_file(&fixture.paths.root, &fixture.paths.root.join("empty.txt"))
                .expect("hash empty");
            assert_eq!(
                empty_oid.as_inner(),
                "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
            );
            let hello_oid = hash_file(&fixture.paths.root, &fixture.paths.root.join("hello.txt"))
                .expect("hash hello");
            assert_eq!(
                hello_oid.as_inner(),
                "ce013625030ba8dba906f756967f9e9ca394464a"
            );
        }
    }

    mod hash_files {
        #![expect(clippy::expect_used, reason = "hash_files fixture must hash cleanly")]
        use super::super::hash_files;
        use crate::checkout::test_support::Fixture;

        #[test]
        fn returns_exact_git_blob_digests_in_order_and_handles_empty_and_quoted_paths() {
            let fixture = Fixture::create();
            assert_eq!(
                hash_files(&fixture.paths.root, &[]).expect("empty"),
                Vec::new()
            );

            fixture.write("empty.txt", b"");
            fixture.write("hello.txt", b"hello\n");
            let files = vec![
                fixture.paths.root.join("empty.txt"),
                fixture.paths.root.join("hello.txt"),
            ];
            let batch = hash_files(&fixture.paths.root, &files).expect("batch");
            let oids: Vec<&str> = batch.iter().map(|oid| oid.as_inner().as_str()).collect();
            assert_eq!(
                oids,
                vec![
                    "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
                    "ce013625030ba8dba906f756967f9e9ca394464a",
                ]
            );

            fixture.write("has\"quote.txt", b"hello\n");
            let quoted = vec![fixture.paths.root.join("has\"quote.txt")];
            let fallback = hash_files(&fixture.paths.root, &quoted).expect("quoted fallback");
            let fallback_oids: Vec<&str> =
                fallback.iter().map(|oid| oid.as_inner().as_str()).collect();
            assert_eq!(
                fallback_oids,
                vec!["ce013625030ba8dba906f756967f9e9ca394464a"]
            );
        }
    }

    mod validate_checkout_file {
        #![expect(
            clippy::expect_used,
            reason = "captured checkout file validation fixture must succeed"
        )]
        use super::super::{CheckoutError, git, validate_checkout_file};
        use crate::checkout::test_support::Fixture;
        use std::os::unix::fs::symlink;

        #[test]
        fn returns_relative_path_and_exact_blob_oid_for_captured_file() {
            let fixture = Fixture::create();
            fixture.write("src/check.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let file = fixture.paths.root.join("src/check.rs");
            let (rel, oid) =
                validate_checkout_file(&fixture.paths.root, &tree, &file).expect("valid");
            assert_eq!(rel, "src/check.rs");
            assert_eq!(oid.as_inner(), "ce013625030ba8dba906f756967f9e9ca394464a");
        }

        #[test]
        fn rejects_modified_bytes_with_absent_or_changed_error() {
            let fixture = Fixture::create();
            fixture.write("src/check.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let file = fixture.paths.root.join("src/check.rs");
            fixture.write("src/check.rs", b"tampered\n");
            let err = validate_checkout_file(&fixture.paths.root, &tree, &file)
                .expect_err("tampered file must fail");
            assert!(matches!(
                err,
                CheckoutError::TestInputAbsentOrChanged { path, tree: seen }
                    if path == file && seen == tree
            ));
        }

        #[test]
        fn accepts_captured_symlink_chain_to_captured_file() {
            let fixture = Fixture::create();
            fixture.write("src/real.rs", b"hello\n");
            let hop_a = fixture.paths.root.join("src/hop_a.rs");
            let hop_b = fixture.paths.root.join("src/hop_b.rs");
            symlink("hop_b.rs", &hop_a).expect("hop a");
            symlink("real.rs", &hop_b).expect("hop b");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let (rel, oid) =
                validate_checkout_file(&fixture.paths.root, &tree, &hop_a).expect("valid chain");
            assert_eq!(rel, "src/real.rs");
            assert_eq!(oid.as_inner(), "ce013625030ba8dba906f756967f9e9ca394464a");
        }

        #[test]
        fn rejects_uncaptured_second_hop_symlink() {
            let fixture = Fixture::create();
            fixture.write("src/real.rs", b"hello\n");
            let hop_a = fixture.paths.root.join("src/hop_a.rs");
            let hop_b = fixture.paths.root.join("src/hop_b.rs");
            symlink("hop_b.rs", &hop_a).expect("hop a");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            symlink("real.rs", &hop_b).expect("uncaptured hop b");
            let err = validate_checkout_file(&fixture.paths.root, &tree, &hop_a)
                .expect_err("uncaptured second hop rejected");
            assert!(matches!(
                err,
                CheckoutError::TestInputUncapturedSymlink { path } if path == hop_b
            ));
        }

        #[test]
        fn rejects_file_outside_checkout() {
            use std::fs;

            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let external = tempfile::tempdir().expect("external dir");
            let outside_file = external.path().join("outside.rs");
            fs::write(&outside_file, b"outside").expect("write outside");
            let err = validate_checkout_file(&fixture.paths.root, &tree, &outside_file)
                .expect_err("outside file must fail");
            assert!(matches!(
                err,
                CheckoutError::TestInputOutsideCheckout { path, source }
                    if path == outside_file && !source.to_string().is_empty()
            ));

            let bad_tree =
                super::super::GitTreeId::try_new("0".repeat(40)).expect("valid zero tree");
            let tree_err = validate_checkout_file(
                &fixture.paths.root,
                &bad_tree,
                &fixture.paths.root.join("src/lib.rs"),
            )
            .expect_err("unknown tree must fail");
            assert!(matches!(
                tree_err,
                CheckoutError::GitCommandFailed { command, stderr }
                    if !command.is_empty() && !stderr.is_empty()
            ));
        }
    }

    mod validate_checkout_symlink {
        #![expect(
            clippy::expect_used,
            reason = "captured checkout symlink validation fixture must succeed"
        )]
        use super::super::{CheckoutError, git, validate_checkout_symlink};
        use crate::checkout::test_support::Fixture;
        use std::fs;
        use std::os::unix::fs::symlink;

        #[test]
        fn returns_relative_path_and_target_for_captured_symlink() {
            let fixture = Fixture::create();
            fixture.write("src/real.txt", b"real");
            let link = fixture.paths.root.join("src/alias.txt");
            symlink("real.txt", &link).expect("symlink");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let (rel, target) =
                validate_checkout_symlink(&fixture.paths.root, &tree, &link).expect("valid");
            assert_eq!(rel, "src/alias.txt");
            assert_eq!(target, "real.txt");
        }

        #[test]
        fn rejects_retargeted_symlink_with_uncaptured_symlink_error() {
            let fixture = Fixture::create();
            fixture.write("src/real.txt", b"real");
            fixture.write("src/other.txt", b"other");
            let link = fixture.paths.root.join("src/alias.txt");
            symlink("real.txt", &link).expect("symlink");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            fs::remove_file(&link).expect("remove old link");
            symlink("other.txt", &link).expect("retarget link");
            let err = validate_checkout_symlink(&fixture.paths.root, &tree, &link)
                .expect_err("retargeted symlink rejected");
            assert!(matches!(
                err,
                CheckoutError::TestInputUncapturedSymlink { path } if path == link
            ));
        }

        #[test]
        fn accepts_captured_dangling_symlink_and_rejects_uncaptured_second_hop() {
            let fixture = Fixture::create();
            fixture.write("src/final.txt", b"ok");
            let dangling = fixture.paths.root.join("src/dangling.txt");
            symlink("missing.txt", &dangling).expect("dangling symlink");
            let hop_a = fixture.paths.root.join("src/hop_a.txt");
            let hop_b = fixture.paths.root.join("src/hop_b.txt");
            symlink("hop_b.txt", &hop_a).expect("hop a");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");

            let (rel, target) = validate_checkout_symlink(&fixture.paths.root, &tree, &dangling)
                .expect("captured dangling symlink accepted");
            assert_eq!(rel, "src/dangling.txt");
            assert_eq!(target, "missing.txt");

            symlink("final.txt", &hop_b).expect("uncaptured hop b");
            let err = validate_checkout_symlink(&fixture.paths.root, &tree, &hop_a)
                .expect_err("uncaptured second hop rejected");
            assert!(matches!(
                err,
                CheckoutError::TestInputUncapturedSymlink { path } if path == hop_b
            ));
        }

        #[test]
        fn rejects_symlink_outside_checkout() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let external = tempfile::tempdir().expect("external dir");
            let target = external.path().join("real.txt");
            fs::write(&target, b"real").expect("write real");
            let outside_link = external.path().join("alias.txt");
            symlink("real.txt", &outside_link).expect("symlink outside");
            let err = validate_checkout_symlink(&fixture.paths.root, &tree, &outside_link)
                .expect_err("outside symlink must fail");
            assert!(matches!(
                err,
                CheckoutError::TestInputSymlinkOutsideCheckout { path, source }
                    if path == outside_link && !source.to_string().is_empty()
            ));
        }
    }

    mod validate_rustc_inputs_with_out_dirs {
        #![expect(
            clippy::expect_used,
            reason = "depfile validation fixture must initialize cleanly"
        )]
        use super::super::{CheckoutError, GitBlobId, git, validate_rustc_inputs_with_out_dirs};
        use crate::checkout::test_support::Fixture;
        use std::collections::BTreeMap;
        use std::fs;
        use std::io::ErrorKind;
        use std::os::unix::fs::symlink;

        #[test]
        fn returns_complete_verified_oid_map_for_sources_and_allowed_out_dir() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let out_dir = fixture.paths.root.join("target/debug/build/demo/out");
            fs::create_dir_all(&out_dir).expect("mkdir out_dir");
            let gen_file = out_dir.join("gen.rs");
            fs::write(&gen_file, b"").expect("write gen.rs");
            let canon_out = out_dir.canonicalize().expect("canonical out_dir");
            let canon_gen = gen_file.canonicalize().expect("canonical gen.rs");
            let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
            let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
            let lib_path = fixture.paths.root.join("src/lib.rs");
            let esc_lib = lib_path.to_string_lossy().replace(' ', "\\ ");
            let esc_gen = gen_file.to_string_lossy().replace(' ', "\\ ");
            fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps dir");
            fs::write(
                &depfile,
                format!(
                    "{}: {esc_lib} {esc_gen}\n{esc_lib}:\n{esc_gen}:\n",
                    artifact.display(),
                ),
            )
            .expect("write depfile");

            let verified = validate_rustc_inputs_with_out_dirs(
                &fixture.paths.root,
                &tree,
                &depfile,
                &artifact,
                &[canon_out],
            )
            .expect("validate with out_dir");
            let expected = BTreeMap::from([
                (
                    String::from("src/lib.rs"),
                    GitBlobId::try_new(String::from("ce013625030ba8dba906f756967f9e9ca394464a"))
                        .expect("valid hello oid"),
                ),
                (
                    canon_gen.to_string_lossy().into_owned(),
                    GitBlobId::try_new(String::from("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"))
                        .expect("valid empty oid"),
                ),
            ]);
            assert_eq!(verified, expected);
        }

        #[test]
        fn accepts_single_line_cargo_depfile_with_blank_lines_and_rejects_extra_nonblank_lines() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let artifact = fixture.paths.root.join("target/debug/demo");
            let depfile = fixture.paths.root.join("target/debug/demo.d");
            let lib_path = fixture.paths.root.join("src/lib.rs");
            let esc_lib = lib_path.to_string_lossy().replace(' ', "\\ ");
            fs::create_dir_all(fixture.paths.root.join("target/debug")).expect("debug dir");
            fs::write(&depfile, format!("{}: {esc_lib}\n\n\n", artifact.display()))
                .expect("write single-line depfile");
            let verified = validate_rustc_inputs_with_out_dirs(
                &fixture.paths.root,
                &tree,
                &depfile,
                &artifact,
                &[],
            )
            .expect("single-line cargo depfile");
            assert_eq!(
                verified,
                BTreeMap::from([(
                    String::from("src/lib.rs"),
                    GitBlobId::try_new(String::from("ce013625030ba8dba906f756967f9e9ca394464a"))
                        .expect("valid hello oid"),
                )])
            );

            fs::write(
                &depfile,
                format!("{}: {esc_lib}\nextra\n", artifact.display()),
            )
            .expect("write unsupported multi-line depfile");
            let err = validate_rustc_inputs_with_out_dirs(
                &fixture.paths.root,
                &tree,
                &depfile,
                &artifact,
                &[],
            )
            .expect_err("extra nonblank line without empty rule rejected");
            assert!(matches!(
                err,
                CheckoutError::DepfileUnsupportedListing { artifact: seen } if seen == artifact
            ));
        }

        #[test]
        fn rejects_symlinked_inputs_in_out_dir_and_checkout() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let out_dir = fixture.paths.root.join("target/debug/build/demo/out");
            fs::create_dir_all(&out_dir).expect("mkdir out_dir");
            let real_gen = out_dir.join("real.rs");
            fs::write(&real_gen, b"").expect("write real.rs");
            let link_gen = out_dir.join("link.rs");
            symlink(&real_gen, &link_gen).expect("symlink in out_dir");
            let canon_out = out_dir.canonicalize().expect("canonical out_dir");
            let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
            let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
            fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps dir");

            let esc_link_gen = link_gen.to_string_lossy().replace(' ', "\\ ");
            fs::write(
                &depfile,
                format!("{}: {esc_link_gen}\n{esc_link_gen}:\n", artifact.display()),
            )
            .expect("write out_dir symlink depfile");
            let out_err = validate_rustc_inputs_with_out_dirs(
                &fixture.paths.root,
                &tree,
                &depfile,
                &artifact,
                &[canon_out],
            )
            .expect_err("symlink inside out_dir rejected");
            assert!(matches!(
                out_err,
                CheckoutError::GeneratedInputSymlink { path } if path == link_gen
            ));

            let src_link = fixture.paths.root.join("src/link.rs");
            symlink("lib.rs", &src_link).expect("symlink in src");
            let esc_src_link = src_link.to_string_lossy().replace(' ', "\\ ");
            fs::write(
                &depfile,
                format!("{}: {esc_src_link}\n{esc_src_link}:\n", artifact.display()),
            )
            .expect("write checkout symlink depfile");
            let src_err = validate_rustc_inputs_with_out_dirs(
                &fixture.paths.root,
                &tree,
                &depfile,
                &artifact,
                &[],
            )
            .expect_err("symlink inside checkout rejected");
            assert!(matches!(
                src_err,
                CheckoutError::TestInputSymlink { path } if path == src_link
            ));
        }

        #[test]
        fn rejects_generated_file_when_out_dir_is_not_allowed() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let out_dir = fixture.paths.root.join("target/debug/build/demo/out");
            fs::create_dir_all(&out_dir).expect("mkdir out_dir");
            let gen_file = out_dir.join("gen.rs");
            fs::write(&gen_file, b"").expect("write gen.rs");
            let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
            let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
            let lib_path = fixture.paths.root.join("src/lib.rs");
            let esc_lib = lib_path.to_string_lossy().replace(' ', "\\ ");
            let esc_gen = gen_file.to_string_lossy().replace(' ', "\\ ");
            fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps dir");
            fs::write(
                &depfile,
                format!(
                    "{}: {esc_lib} {esc_gen}\n{esc_lib}:\n{esc_gen}:\n",
                    artifact.display(),
                ),
            )
            .expect("write depfile");

            let err = validate_rustc_inputs_with_out_dirs(
                &fixture.paths.root,
                &tree,
                &depfile,
                &artifact,
                &[],
            )
            .expect_err("disallowed out_dir file must fail");
            assert!(matches!(
                err,
                CheckoutError::TestInputAbsentOrChanged { path, tree: seen }
                    if path == gen_file && seen == tree
            ));
        }

        #[test]
        fn rejects_unreadable_depfile() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
            let depfile = fixture.paths.root.join("target/debug/deps/missing.d");
            let err = validate_rustc_inputs_with_out_dirs(
                &fixture.paths.root,
                &tree,
                &depfile,
                &artifact,
                &[],
            )
            .expect_err("missing depfile must fail");
            assert!(matches!(
                err,
                CheckoutError::DepfileRead { path, source } if path == depfile && source.kind() == ErrorKind::NotFound
            ));
        }

        #[test]
        fn rejects_depfile_missing_rule_for_artifact() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
            let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
            fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps dir");
            fs::write(&depfile, "other.rlib: src/lib.rs\n").expect("write depfile");
            let err = validate_rustc_inputs_with_out_dirs(
                &fixture.paths.root,
                &tree,
                &depfile,
                &artifact,
                &[],
            )
            .expect_err("missing rule must fail");
            assert!(matches!(
                err,
                CheckoutError::DepfileMissingRule { artifact: seen } if seen == artifact
            ));
        }

        #[test]
        fn rejects_depfile_with_duplicate_artifact_rule() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
            let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
            let lib_path = fixture.paths.root.join("src/lib.rs");
            let esc_lib = lib_path.to_string_lossy().replace(' ', "\\ ");
            fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps dir");
            fs::write(
                &depfile,
                format!(
                    "{}: {esc_lib}\n{}: {esc_lib}\n{esc_lib}:\n",
                    artifact.display(),
                    artifact.display(),
                ),
            )
            .expect("write duplicate depfile");
            let err = validate_rustc_inputs_with_out_dirs(
                &fixture.paths.root,
                &tree,
                &depfile,
                &artifact,
                &[],
            )
            .expect_err("duplicate rule must fail");
            assert!(matches!(
                err,
                CheckoutError::DepfileAmbiguousRule { artifact: seen } if seen == artifact
            ));
        }

        #[test]
        fn rejects_input_outside_checkout_when_not_in_allowed_out_dir() {
            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let external_dir = tempfile::tempdir().expect("external dir");
            let outside_file = external_dir.path().join("outside.rs");
            fs::write(&outside_file, b"pub fn outside() {}\n").expect("write outside");
            let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
            let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
            let esc_outside = outside_file.to_string_lossy().replace(' ', "\\ ");
            fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps dir");
            fs::write(
                &depfile,
                format!("{}: {esc_outside}\n{esc_outside}:\n", artifact.display()),
            )
            .expect("write outside depfile");
            let err = validate_rustc_inputs_with_out_dirs(
                &fixture.paths.root,
                &tree,
                &depfile,
                &artifact,
                &[],
            )
            .expect_err("outside checkout input must fail");
            assert!(matches!(
                err,
                CheckoutError::TestInputOutsideCheckout { path, source } if path == outside_file && !source.to_string().is_empty()
            ));
        }

        #[test]
        fn rejects_non_utf8_artifact_empty_prereq_and_missing_prereq() {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt as _;
            use std::path::Path;

            let fixture = Fixture::create();
            fixture.write("src/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let deps_dir = fixture.paths.root.join("target/debug/deps");
            fs::create_dir_all(&deps_dir).expect("deps dir");
            let artifact = deps_dir.join("demo.rlib");
            let depfile = deps_dir.join("demo.d");

            let bad_artifact = Path::new(OsStr::from_bytes(b"bad\xff.rlib"));
            assert!(matches!(
                validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    bad_artifact,
                    &[],
                )
                .expect_err("non-utf8 output path fails"),
                CheckoutError::NonUtf8TestArtifact
            ));

            fs::write(&depfile, format!("{}: \n", artifact.display())).expect("empty prereq dep");
            assert!(matches!(
                validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("empty prereq list fails"),
                CheckoutError::DepfileMissingRule { artifact: seen } if seen == artifact
            ));

            let missing_src = fixture.paths.root.join("src/missing.rs");
            let esc_missing = missing_src.to_string_lossy().replace(' ', "\\ ");
            fs::write(
                &depfile,
                format!("{}: {esc_missing}\n{esc_missing}:\n", artifact.display()),
            )
            .expect("missing prereq dep");
            assert!(matches!(
                validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("missing prereq fails"),
                CheckoutError::Io(io_err) if io_err.kind() == ErrorKind::NotFound
            ));
        }

        #[test]
        fn rejects_intermediate_symlink_dirs_in_out_dir_and_checkout() {
            let fixture = Fixture::create();
            fixture.write("src/real_sub/lib.rs", b"hello\n");
            let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
            let deps_dir = fixture.paths.root.join("target/debug/deps");
            fs::create_dir_all(&deps_dir).expect("deps dir");
            let artifact = deps_dir.join("demo.rlib");
            let depfile = deps_dir.join("demo.d");

            let out_dir = fixture.paths.root.join("target/debug/build/demo/out");
            let out_real = out_dir.join("real_sub");
            fs::create_dir_all(&out_real).expect("out real sub");
            fs::write(out_real.join("gen.rs"), b"").expect("write gen");
            let out_link = out_dir.join("sub_link");
            symlink("real_sub", &out_link).expect("symlink subdir in out_dir");
            let nested_gen = out_link.join("gen.rs");
            let esc_nested_gen = nested_gen.to_string_lossy().replace(' ', "\\ ");
            fs::write(
                &depfile,
                format!(
                    "{}: {esc_nested_gen}\n{esc_nested_gen}:\n",
                    artifact.display()
                ),
            )
            .expect("nested out_dir symlink dep");
            assert!(matches!(
                validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[out_dir.canonicalize().expect("canon out_dir")],
                )
                .expect_err("intermediate out_dir symlink fails"),
                CheckoutError::GeneratedInputSymlink { path } if path == out_link
            ));

            let src_link = fixture.paths.root.join("src/sub_link");
            symlink("real_sub", &src_link).expect("symlink subdir in src");
            let nested_src = src_link.join("lib.rs");
            let esc_nested_src = nested_src.to_string_lossy().replace(' ', "\\ ");
            fs::write(
                &depfile,
                format!(
                    "{}: {esc_nested_src}\n{esc_nested_src}:\n",
                    artifact.display()
                ),
            )
            .expect("nested checkout symlink dep");
            assert!(matches!(
                validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("intermediate checkout symlink fails"),
                CheckoutError::TestInputSymlink { path } if path == src_link
            ));

            let esc_out_dir = out_real.to_string_lossy().replace(' ', "\\ ");
            fs::write(
                &depfile,
                format!("{}: {esc_out_dir}\n{esc_out_dir}:\n", artifact.display()),
            )
            .expect("out_dir directory dep");
            assert!(matches!(
                validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[out_dir.canonicalize().expect("canon out_dir")],
                )
                .expect_err("directory inside out_dir fails git hash-object"),
                CheckoutError::GitCommandFailed { command, stderr }
                    if !command.is_empty() && !stderr.is_empty()
            ));

            let real_lib = fixture.paths.root.join("src/real_sub/lib.rs");
            let esc_real_lib = real_lib.to_string_lossy().replace(' ', "\\ ");
            fs::write(
                &depfile,
                format!("{}: {esc_real_lib}\n{esc_real_lib}:\n", artifact.display()),
            )
            .expect("real lib dep");
            let bad_tree =
                super::super::GitTreeId::try_new("0".repeat(40)).expect("valid zero tree");
            assert!(matches!(
                validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &bad_tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("unknown tree fails regular_input_blob"),
                CheckoutError::GitCommandFailed { command, stderr }
                    if !command.is_empty() && !stderr.is_empty()
            ));
        }
    }
}

#[cfg(test)]
mod proptests {
    /// Preserve any diagnostic content verbatim for each failure kind.
    mod checkout_failure {
        mod display {
            mod fmt {
                use crate::checkout::CheckoutFailure::{Incomplete, Superseded};
                use crate::checkout::test_support::cases;
                proptest::proptest! {
                    #![proptest_config(cases(64))]
                    #[test] fn forwards_arbitrary_detail(detail in ".{0,48}") {
                        for failure in [Incomplete(detail.clone()), Superseded(detail.clone())] {
                            assert_eq!(failure.to_string(), detail);
                        }
                    }
                }
            }
        }
    }

    /// Immutable endpoint readers.
    mod comparison {
        /// Exercise `changes` at its Git endpoints.
        mod changes {
            use crate::checkout::test_support::{cases, endpoints};
            proptest::proptest! {#![proptest_config(cases(2))] #[test] fn reads_the_pinned_source(name in "[a-k]{1,6}") {endpoints(&name);}}
        }

        /// Exercise `before` at its Git endpoints.
        mod before {
            use crate::checkout::test_support::{cases, endpoints};
            proptest::proptest! {#![proptest_config(cases(2))] #[test] fn reads_the_pinned_source(name in "[a-k]{1,6}") {endpoints(&name);}}
        }

        /// Exercise `after` at its Git endpoints.
        mod after {
            use crate::checkout::test_support::{cases, endpoints};
            proptest::proptest! {#![proptest_config(cases(2))] #[test] fn reads_the_pinned_source(name in "[a-k]{1,6}") {endpoints(&name);}}
        }

        /// Exercise `working` at its Git endpoints.
        mod working {
            use crate::checkout::test_support::{cases, endpoints};
            proptest::proptest! {#![proptest_config(cases(2))] #[test] fn reads_the_pinned_source(name in "[a-k]{1,6}") {endpoints(&name);}}
        }

        /// Exercise `left_endpoint` at its Git endpoints.
        mod left_endpoint {
            use crate::checkout::test_support::{cases, endpoints};
            proptest::proptest! {#![proptest_config(cases(2))] #[test] fn reads_the_pinned_source(name in "[a-k]{1,6}") {endpoints(&name);}}
        }
    }

    /// Evidence for `root`.
    mod root {
        use crate::checkout::test_support::cases;
        proptest::proptest! {
        #![proptest_config(cases(2))]
        #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::test_support::current_directory(&name); }
        }
    }

    /// Public owner of these scenarios.
    mod checkout {
        /// Exercise `comparison` at its Git endpoints.
        mod comparison {
            use crate::checkout::test_support::{cases, endpoints};
            proptest::proptest! {#![proptest_config(cases(2))] #[test] fn reads_the_pinned_source(name in "[a-k]{1,6}") {endpoints(&name);}}
        }

        mod working_file {
            use crate::checkout::test_support::{captured_file, cases};
            use proptest::{collection::vec, num::u8::ANY};
            proptest::proptest! {
                #![proptest_config(cases(3))]
                #[test]
                fn reads_captured_bytes(name in "source_[a-z]{1,6}", source in vec(ANY, 0..24)) {
                    captured_file(&name, &source);
                }
            }
        }

        mod working_blob {
            use crate::checkout::test_support::{captured_blob, cases};
            use proptest::{collection::vec, num::u8::ANY};
            proptest::proptest! {
                #![proptest_config(cases(3))]
                #[test]
                fn retains_captured_identity_and_bytes(name in "source_[a-z]{1,6}", source in vec(ANY, 0..24)) {
                    captured_blob(&name, &source);
                }
            }
        }

        /// Evidence for `capture`.
        mod capture {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::capture_paths(&name); }
            }
        }

        /// Evidence for `root`.
        mod root {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::anchored(&name); }
            }
        }

        /// Evidence for `tree`.
        mod tree {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::tree(&name); }
            }
        }

        /// Evidence for `compare`.
        mod compare {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::compare(&name); }
            }
        }

        /// Evidence for `check`.
        mod check {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::foreign(&name); }
            }
        }

        /// Evidence for `finish`.
        mod finish {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::finish(&name); }
            }
        }

        /// Post-run attestation preserves watcher, identity, seed, and content invariants.
        mod attest_post_run {
            #![expect(
                clippy::expect_used,
                reason = "generated relative names create valid fixture files and symlinks"
            )]
            use crate::checkout::test_support::{
                Fixture, cases, with_silent_watch, with_silent_watch_on_marker,
            };
            use crate::checkout::{CheckoutError, CheckoutFailure};
            use notify::event::{DataChange, ModifyKind};
            use notify::{Event, EventKind};
            use std::fs::{self, OpenOptions};
            use std::io::Write as _;
            use std::os::unix::fs::symlink;
            use std::path::PathBuf;

            proptest::proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn enforces_content_identity_seed_and_provenance_contracts(
                    stem in "[a-z]{2,8}",
                    token in "[a-z0-9]{1,12}",
                ) {
                    let rel = format!("src/{stem}.rs");
                    let rel_link = format!("src/{stem}_link.rs");
                    let existing_seed = PathBuf::from(format!("proptest-regressions/{stem}_old.txt"));
                    let new_seed = PathBuf::from(format!("proptest-regressions/{stem}_new.txt"));

                    // Seeds: new ok, in-place append ok, atomic swap Superseded.
                    let seed_fixture = Fixture::create();
                    seed_fixture.write(&rel, b"pub fn ok() {}\n");
                    seed_fixture.write(
                        &format!("proptest-regressions/{stem}_old.txt"),
                        format!("cc {token}\n").as_bytes(),
                    );
                    with_silent_watch(
                        &seed_fixture,
                        &[existing_seed.clone(), new_seed],
                        |snapshot, _send| {
                            snapshot.attest_post_run().expect("unchanged passes");
                            seed_fixture.write(
                                &format!("proptest-regressions/{stem}_new.txt"),
                                format!("cc {token}\n").as_bytes(),
                            );
                            snapshot.attest_post_run().expect("new seed passes");
                            let existing_path = seed_fixture.paths.root.join(&existing_seed);
                            OpenOptions::new()
                                .append(true)
                                .open(&existing_path)
                                .expect("open existing seed")
                                .write_all(b"cc next\n")
                                .expect("append existing seed");
                            snapshot.attest_post_run().expect("in-place append passes");
                            fs::create_dir_all(seed_fixture.paths.root.join("target"))
                                .expect("target dir");
                            let swap = seed_fixture.paths.root.join("target/seed_swap.txt");
                            fs::write(&swap, format!("cc {token}\ncc next\n")).expect("write swap");
                            fs::rename(&swap, &existing_path).expect("swap seed inode");
                            assert!(matches!(
                                snapshot.attest_post_run(),
                                Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                    if detail.contains("captured file identity")
                            ));
                            assert!(matches!(
                                snapshot.check(),
                                Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                            ));
                        },
                    );

                    // Content edit, deletion, and equal-target symlink swap.
                    let edit_fixture = Fixture::create();
                    edit_fixture.write(&rel, b"pub fn ok() {}\n");
                    with_silent_watch(&edit_fixture, &[], |snapshot, _send| {
                        edit_fixture.write(&rel, format!("pub fn edited_{token}() {{}}\n").as_bytes());
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                if detail.contains(&rel)
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    });

                    let del_fixture = Fixture::create();
                    del_fixture.write(&rel, b"pub fn ok() {}\n");
                    with_silent_watch(&del_fixture, &[], |snapshot, _send| {
                        fs::remove_file(del_fixture.paths.root.join(&rel)).expect("delete file");
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                if detail.contains(&rel)
                        ));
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
                        fs::create_dir_all(link_fixture.paths.root.join("target"))
                            .expect("target dir");
                        let swap = link_fixture.paths.root.join("target/link_swap.rs");
                        symlink(format!("{stem}.rs"), &swap).expect("create swap link");
                        fs::rename(&swap, &link_path).expect("swap symlink");
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                if detail.contains("captured file identity")
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    });

                    let queued_fixture = Fixture::create();
                    queued_fixture.write(&rel, b"pub fn ok() {}\n");
                    let queued_target = queued_fixture.paths.root.join(&rel);
                    with_silent_watch(&queued_fixture, &[], |snapshot, send| {
                        let _sent = send.send(Ok(Event::new(EventKind::Modify(
                            ModifyKind::Data(DataChange::Content),
                        ))
                        .add_path(queued_target)));
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    });

                    // Trailing boundary pin, capture error Incomplete, queued & boundary Superseded, and swap-before-error.
                    let trail_fixture = Fixture::create();
                    trail_fixture.write(&rel, b"pub fn ok() {}\n");
                    let trail_target = trail_fixture.paths.root.join(&rel);
                    with_silent_watch_on_marker(
                        &trail_fixture,
                        &[],
                        move |marker_index, _marker, sender| {
                            if marker_index == 1 {
                                let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                    ModifyKind::Data(DataChange::Content),
                                ))
                                .add_path(trail_target.clone())));
                            }
                        },
                        |snapshot, _send| {
                            assert!(matches!(
                                snapshot.attest_post_run(),
                                Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                            ));
                            assert!(matches!(
                                snapshot.check(),
                                Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                            ));
                        },
                    );

                    let inc_fixture = Fixture::create();
                    inc_fixture.write("z.rs", b"pub fn z() {}\n");
                    inc_fixture.commit();
                    with_silent_watch(&inc_fixture, &[], |snapshot, _send| {
                        let z_path = inc_fixture.paths.root.join("z.rs");
                        fs::remove_file(&z_path).expect("remove z");
                        fs::create_dir_all(&z_path).expect("dir z");
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Incomplete(_)))
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Incomplete(_)))
                        ));
                    });

                    let boundary_fixture = Fixture::create();
                    boundary_fixture.write("z.rs", b"pub fn z() {}\n");
                    boundary_fixture.commit();
                    let boundary_target = boundary_fixture.paths.root.join("z.rs");
                    with_silent_watch_on_marker(
                        &boundary_fixture,
                        &[],
                        move |marker_index, _marker, sender| {
                            if marker_index == 1 {
                                let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                    ModifyKind::Data(DataChange::Content),
                                ))
                                .add_path(boundary_target.clone())));
                            }
                        },
                        |snapshot, _send| {
                            let z_path = boundary_fixture.paths.root.join("z.rs");
                            fs::remove_file(&z_path).expect("remove z");
                            fs::create_dir_all(&z_path).expect("dir z");
                            assert!(matches!(
                                snapshot.attest_post_run(),
                                Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                            ));
                            assert!(matches!(
                                snapshot.check(),
                                Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                            ));
                        },
                    );

                    let swap_err_fixture = Fixture::create();
                    swap_err_fixture.write("a.rs", b"pub fn a() {}\n");
                    swap_err_fixture.write("z.rs", b"pub fn z() {}\n");
                    swap_err_fixture.commit();
                    with_silent_watch(&swap_err_fixture, &[], |snapshot, _send| {
                        fs::create_dir_all(swap_err_fixture.paths.root.join("target"))
                            .expect("target dir");
                        let a_swap = swap_err_fixture.paths.root.join("target/a_swap.rs");
                        fs::write(&a_swap, b"pub fn a() {}\n").expect("write a swap");
                        fs::rename(&a_swap, swap_err_fixture.paths.root.join("a.rs"))
                            .expect("swap a");
                        let z_path = swap_err_fixture.paths.root.join("z.rs");
                        fs::remove_file(&z_path).expect("remove z");
                        fs::create_dir_all(&z_path).expect("dir z");
                        assert!(matches!(
                            snapshot.attest_post_run(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                if detail.contains("a.rs")
                        ));
                        assert!(matches!(
                            snapshot.check(),
                            Err(CheckoutError::Failure(CheckoutFailure::Superseded(_)))
                        ));
                    });
                }

                #[test]
                fn resolves_competing_boundary_and_observed_witnesses_before_latching(
                    stem in "[a-z]{2,8}",
                ) {
                    let rel = format!("src/{stem}.rs");
                    let rel_other = format!("src/{stem}_other.rs");

                    let race_fixture = Fixture::create();
                    race_fixture.write(&rel, b"pub fn ok() {}\n");
                    race_fixture.write(&rel_other, b"pub fn other() {}\n");
                    let other_target = race_fixture.paths.root.join(&rel_other);
                    with_silent_watch_on_marker(
                        &race_fixture,
                        &[],
                        move |marker_index, _marker, sender| {
                            if marker_index == 1 {
                                let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                    ModifyKind::Data(DataChange::Content),
                                ))
                                .add_path(other_target.clone())));
                            }
                        },
                        |snapshot, _send| {
                            fs::create_dir_all(race_fixture.paths.root.join("target"))
                                .expect("target dir");
                            let swap = race_fixture.paths.root.join("target/lib_swap.rs");
                            fs::write(&swap, b"pub fn ok() {}\n").expect("write swap");
                            fs::rename(&swap, race_fixture.paths.root.join(&rel))
                                .expect("swap rel");
                            assert!(matches!(
                                snapshot.attest_post_run(),
                                Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                    if detail.contains(&rel_other)
                            ));
                            assert!(matches!(
                                snapshot.check(),
                                Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                    if detail.contains(&rel_other)
                            ));
                        },
                    );

                    let win_fixture = Fixture::create();
                    win_fixture.write(&rel, b"pub fn ok() {}\n");
                    with_silent_watch_on_marker(
                        &win_fixture,
                        &[],
                        move |marker_index, _marker, sender| {
                            if marker_index == 1 {
                                let _sent =
                                    sender.send(Err(notify::Error::generic("boundary failed")));
                            }
                        },
                        |snapshot, _send| {
                            fs::create_dir_all(win_fixture.paths.root.join("target"))
                                .expect("target dir");
                            let swap = win_fixture.paths.root.join("target/win_swap.rs");
                            fs::write(&swap, b"pub fn ok() {}\n").expect("write swap");
                            fs::rename(&swap, win_fixture.paths.root.join(&rel))
                                .expect("swap rel");
                            assert!(matches!(
                                snapshot.attest_post_run(),
                                Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                    if detail.contains("captured file identity")
                            ));
                            assert!(matches!(
                                snapshot.check(),
                                Err(CheckoutError::Failure(CheckoutFailure::Superseded(detail)))
                                    if detail.contains("captured file identity")
                            ));
                        },
                    );
                }
            }
        }

        /// Combining validation and replacement preserves every Superseded witness.
        mod combine_observed_failure {
            use crate::checkout::test_support::cases;
            use crate::checkout::{Checkout, CheckoutFailure};
            use proptest::prelude::*;
            use std::path::Path;

            proptest! {
                #![proptest_config(cases(8))]
                #[test]
                fn preserves_superseded_over_incomplete_across_generated_inputs(
                    stem in "[a-z]{2,8}",
                    detail in "[a-z0-9 _:-]{1,24}",
                ) {
                    let rel = format!("src/{stem}.rs");
                    let path = Path::new(&rel);
                    prop_assert_eq!(Checkout::combine_observed_failure(Ok(()), None), Ok(()));
                    prop_assert_eq!(
                        Checkout::combine_observed_failure(
                            Err(CheckoutFailure::Incomplete(detail.clone())),
                            None,
                        ),
                        Err(CheckoutFailure::Incomplete(detail.clone()))
                    );
                    let expected_swap = Err(CheckoutFailure::Superseded(format!(
                        "superseded: {rel} does not match its captured file identity"
                    )));
                    prop_assert_eq!(
                        &Checkout::combine_observed_failure(Ok(()), Some(path)),
                        &expected_swap
                    );
                    prop_assert_eq!(
                        &Checkout::combine_observed_failure(
                            Err(CheckoutFailure::Incomplete(detail.clone())),
                            Some(path),
                        ),
                        &expected_swap
                    );
                    let superseded = Err(CheckoutFailure::Superseded(detail));
                    prop_assert_eq!(
                        &Checkout::combine_observed_failure(superseded.clone(), None),
                        &superseded
                    );
                    prop_assert_eq!(
                        &Checkout::combine_observed_failure(superseded.clone(), Some(path)),
                        &superseded
                    );
                }
            }
        }

        /// Preserve provenance across different source names and error text.
        mod finish_attested {
            #![expect(
                clippy::expect_used,
                reason = "generated relative paths create valid fixture files and symlinks"
            )]
            use crate::checkout::CheckoutFailure;
            use crate::checkout::test_support::{
                Fixture, cases, with_silent_watch, with_silent_watch_on_marker,
            };
            use notify::event::{DataChange, ModifyKind};
            use notify::{Event, EventKind};
            use std::fs::{self, OpenOptions};
            use std::io::Write as _;
            use std::os::unix::fs::symlink;
            use std::path::PathBuf;

            proptest::proptest! {
                #![proptest_config(cases(2))]
                #[test] fn distinguishes_the_observation(name in "[a-k]{1,9}") { super::super::super::test_support::attested(&name); }
            }

            proptest::proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn enforces_identity_seeds_content_deletion_and_capture_precedence_without_os_events(
                    stem in "[a-z]{2,8}",
                    token in "[a-z0-9]{1,12}",
                ) {
                    let rel = format!("src/{stem}.rs");
                    let rel_link = format!("src/{stem}_link.rs");

                    // Unchanged tree + unchanged-tree regular file swap.
                    let fixture = Fixture::create();
                    fixture.write(&rel, b"pub fn ok() {}\n");
                    with_silent_watch(&fixture, &[], |snapshot, _send| {
                        snapshot.finish_attested().expect("unchanged tree passes");
                        fs::create_dir_all(fixture.paths.root.join("target")).expect("target dir");
                        let replacement = fixture.paths.root.join("target/replacement.rs");
                        fs::write(&replacement, b"pub fn ok() {}\n").expect("write replacement");
                        fs::rename(&replacement, fixture.paths.root.join(&rel))
                            .expect("swap inode");
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Superseded(detail))
                                if detail.contains("captured file identity")
                        ));
                    });

                    // Equal-target symlink swap.
                    let link_fixture = Fixture::create();
                    link_fixture.write(&rel, b"pub fn ok() {}\n");
                    let link_path = link_fixture.paths.root.join(&rel_link);
                    symlink(format!("{stem}.rs"), &link_path).expect("create symlink");
                    with_silent_watch(&link_fixture, &[], |snapshot, _send| {
                        fs::create_dir_all(link_fixture.paths.root.join("target"))
                            .expect("target dir");
                        let link_swap = link_fixture.paths.root.join("target/link_swap.rs");
                        symlink(format!("{stem}.rs"), &link_swap).expect("create swap symlink");
                        fs::rename(&link_swap, &link_path).expect("swap symlink inode");
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Superseded(detail))
                                if detail.contains("captured file identity")
                        ));
                    });

                    // All four seed cases.
                    let seed_fixture = Fixture::create();
                    seed_fixture.write(&rel, b"pub fn ok() {}\n");
                    let existing_seed = PathBuf::from(format!("proptest-regressions/{stem}_old.txt"));
                    let new_seed = PathBuf::from(format!("proptest-regressions/{stem}_new.txt"));
                    seed_fixture.write(
                        &format!("proptest-regressions/{stem}_old.txt"),
                        format!("cc {token}\n").as_bytes(),
                    );
                    with_silent_watch(
                        &seed_fixture,
                        &[existing_seed.clone(), new_seed],
                        |snapshot, _send| {
                            seed_fixture.write(
                                &format!("proptest-regressions/{stem}_new.txt"),
                                format!("cc {token}\n").as_bytes(),
                            );
                            snapshot.finish_attested().expect("new seed passes");

                            let existing_path = seed_fixture.paths.root.join(&existing_seed);
                            OpenOptions::new()
                                .append(true)
                                .open(&existing_path)
                                .expect("open existing seed")
                                .write_all(b"cc next\n")
                                .expect("append existing seed");
                            snapshot.finish_attested().expect("in-place seed append passes");

                            OpenOptions::new()
                                .write(true)
                                .truncate(true)
                                .open(&existing_path)
                                .expect("truncate existing seed")
                                .write_all(b"")
                                .expect("clear seed");
                            assert!(matches!(
                                snapshot.finish_attested(),
                                Err(CheckoutFailure::Superseded(_))
                            ));

                            fs::create_dir_all(seed_fixture.paths.root.join("target"))
                                .expect("target dir");
                            let swap = seed_fixture.paths.root.join("target/seed_swap.txt");
                            fs::write(&swap, format!("cc {token}\ncc next\n"))
                                .expect("write seed swap");
                            fs::rename(&swap, &existing_path).expect("swap seed inode");
                            assert!(matches!(
                                snapshot.finish_attested(),
                                Err(CheckoutFailure::Superseded(detail))
                                    if detail.contains("captured file identity")
                            ));
                        },
                    );

                    // Disjoint content edit + deletion.
                    let edit_fixture = Fixture::create();
                    edit_fixture.write(&rel, b"pub fn ok() {}\n");
                    with_silent_watch(&edit_fixture, &[], |snapshot, _send| {
                        edit_fixture.write(&rel, format!("pub fn edited_{token}() {{}}\n").as_bytes());
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Superseded(detail)) if detail.contains(&rel)
                        ));
                        fs::remove_file(edit_fixture.paths.root.join(&rel)).expect("delete file");
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Superseded(detail)) if detail.contains(&rel)
                        ));
                    });

                    // Capture error precedence: Incomplete alone, Superseded if earlier file was swapped.
                    let err_fixture = Fixture::create();
                    err_fixture.write("a.rs", b"pub fn a() {}\n");
                    err_fixture.write("z.rs", b"pub fn z() {}\n");
                    err_fixture.commit();
                    with_silent_watch(&err_fixture, &[], |snapshot, _send| {
                        let z_path = err_fixture.paths.root.join("z.rs");
                        fs::remove_file(&z_path).expect("remove z.rs");
                        fs::create_dir_all(&z_path).expect("replace z.rs with directory");
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Incomplete(_))
                        ));
                        fs::create_dir_all(err_fixture.paths.root.join("target"))
                            .expect("target dir");
                        let a_swap = err_fixture.paths.root.join("target/a_swap.rs");
                        fs::write(&a_swap, b"pub fn a() {}\n").expect("write a swap");
                        fs::rename(&a_swap, err_fixture.paths.root.join("a.rs"))
                            .expect("swap a.rs");
                        assert!(matches!(
                            snapshot.finish_attested(),
                            Err(CheckoutFailure::Superseded(detail)) if detail.contains("a.rs")
                        ));
                    });
                }

                #[test]
                fn pins_second_boundary_and_preserves_superseded_over_boundary_incomplete(
                    stem in "[a-z]{2,8}",
                ) {
                    let rel = format!("src/{stem}.rs");
                    let rel_other = format!("src/{stem}_other.rs");

                    let pin_fixture = Fixture::create();
                    pin_fixture.write(&rel, b"pub fn ok() {}\n");
                    let pin_target = pin_fixture.paths.root.join(&rel);
                    with_silent_watch_on_marker(
                        &pin_fixture,
                        &[],
                        move |marker_index, _marker, sender| {
                            if marker_index == 2 {
                                let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                    ModifyKind::Data(DataChange::Content),
                                ))
                                .add_path(pin_target.clone())));
                            }
                        },
                        |snapshot, _send| {
                            assert!(matches!(
                                snapshot.finish_attested(),
                                Err(CheckoutFailure::Superseded(detail)) if detail.contains(&rel)
                            ));
                        },
                    );

                    let race_fixture = Fixture::create();
                    race_fixture.write(&rel, b"pub fn ok() {}\n");
                    race_fixture.write(&rel_other, b"pub fn other() {}\n");
                    let other_target = race_fixture.paths.root.join(&rel_other);
                    with_silent_watch_on_marker(
                        &race_fixture,
                        &[],
                        move |marker_index, _marker, sender| {
                            if marker_index == 2 {
                                let _sent = sender.send(Ok(Event::new(EventKind::Modify(
                                    ModifyKind::Data(DataChange::Content),
                                ))
                                .add_path(other_target.clone())));
                            }
                        },
                        |snapshot, _send| {
                            fs::create_dir_all(race_fixture.paths.root.join("target"))
                                .expect("target dir");
                            let swap = race_fixture.paths.root.join("target/lib_swap.rs");
                            fs::write(&swap, b"pub fn ok() {}\n").expect("write swap");
                            fs::rename(&swap, race_fixture.paths.root.join(&rel))
                                .expect("swap rel");
                            assert!(matches!(
                                snapshot.finish_attested(),
                                Err(CheckoutFailure::Superseded(detail))
                                    if detail.contains(&rel_other)
                            ));
                        },
                    );

                    let inc_fixture = Fixture::create();
                    inc_fixture.write(&rel, b"pub fn ok() {}\n");
                    with_silent_watch_on_marker(
                        &inc_fixture,
                        &[],
                        move |marker_index, _marker, sender| {
                            if marker_index == 2 {
                                let _sent =
                                    sender.send(Err(notify::Error::generic("boundary failed")));
                            }
                        },
                        |snapshot, _send| {
                            assert!(matches!(
                                snapshot.finish_attested(),
                                Err(CheckoutFailure::Incomplete(detail))
                                    if detail.contains("boundary failed")
                            ));
                        },
                    );

                    let win_fixture = Fixture::create();
                    win_fixture.write(&rel, b"pub fn ok() {}\n");
                    with_silent_watch_on_marker(
                        &win_fixture,
                        &[],
                        move |marker_index, _marker, sender| {
                            if marker_index == 2 {
                                let _sent =
                                    sender.send(Err(notify::Error::generic("boundary failed")));
                            }
                        },
                        |snapshot, _send| {
                            fs::create_dir_all(win_fixture.paths.root.join("target"))
                                .expect("target dir");
                            let swap = win_fixture.paths.root.join("target/win_swap.rs");
                            fs::write(&swap, b"pub fn ok() {}\n").expect("write swap");
                            fs::rename(&swap, win_fixture.paths.root.join(&rel))
                                .expect("swap rel");
                            assert!(matches!(
                                snapshot.finish_attested(),
                                Err(CheckoutFailure::Superseded(detail))
                                    if detail.contains("captured file identity")
                            ));
                        },
                    );
                }
            }
        }

        /// Evidence for `run`.
        mod run {
            use crate::checkout::test_support::cases;
            proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test] fn preserves_its_contract(name in "[a-k]{1,9}") { super::super::super::test_support::command(&name); }
            }
        }

        mod run_with_timeout {
            #![expect(
                clippy::expect_used,
                reason = "timeout command fixture must succeed for ASCII payloads"
            )]
            use crate::checkout::test_support::{Fixture, cases, checkout};
            use crate::checkout::{
                CheckoutError, CheckoutFailure, TimedOutput, TimeoutBudget, git,
            };
            use proptest::prelude::*;
            use std::path::PathBuf;
            use std::process::Command;

            proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn closes_blob_store_captures_stdout_and_detects_tampering(
                    stem in "[a-z]{2,8}",
                    token in "[a-z0-9]{1,12}",
                ) {
                    let fixture = Fixture::create();
                    let rel = format!("src/{stem}.rs");
                    fixture.write(&rel, b"pub fn ok() {}\n");
                    let snapshot = checkout(&fixture);
                    prop_assert_eq!(
                        snapshot
                            .working_file(&PathBuf::from(&rel))
                            .expect("prime blob store"),
                        Some(b"pub fn ok() {}\n".to_vec())
                    );
                    prop_assert!(git::test_support::has_open_reader(&snapshot.blobs));
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", "printf '%s' \"$1\"", "_", &token]);
                    let outcome = snapshot
                        .run_with_timeout(
                            &mut cmd,
                            TimeoutBudget::try_new(5_000, 5_000).expect("valid budget"),
                        )
                        .expect("run_with_timeout");
                    prop_assert!(!git::test_support::has_open_reader(&snapshot.blobs));
                    let matched = matches!(
                        outcome,
                        TimedOutput::Exited(output)
                            if output.status.success() && output.stdout == token.as_bytes()
                    );
                    prop_assert!(matched);

                    let mut tamper = Command::new("/bin/sh");
                    tamper
                        .args([
                            "-c",
                            "printf 'pub fn edited_%s() {}\\n' \"$2\" > \"$1\"",
                            "_",
                        ])
                        .arg(fixture.paths.root.join(&rel))
                        .arg(&token);
                    let tamper_outcome = snapshot.run_with_timeout(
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
                    let outcome = snapshot
                        .run_with_timeout(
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
                    let outcome = snapshot
                        .run_with_timeout(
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
            }
        }

        mod capture_attested {
            #![expect(
                clippy::expect_used,
                reason = "attested capture fixture must succeed in generated repo"
            )]
            use crate::checkout::test_support::{Fixture, cases, resolve_real_git};
            use crate::checkout::{Checkout, CheckoutFailure, git};
            use crate::test_support::{plain_git, write_test_executable};
            use proptest::prelude::*;
            use std::env;
            use std::fs;
            use std::path::PathBuf;
            use std::process::Command;

            const PROBE: &str =
                "checkout::test_support::assert_boundary_root_replacement_returns_superseded";

            proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn matches_git_tree_and_captured_file_bytes(
                    stem in "[a-z]{2,8}",
                    body in "[a-z0-9]{1,16}",
                ) {
                    let fixture = Fixture::create();
                    let rel = format!("src/{stem}.txt");
                    fixture.write(&rel, body.as_bytes());
                    let expected_tree =
                        git::capture(&fixture.paths, |_, _| ()).expect("expected tree");
                    let target = fixture.paths.root.join("target");
                    let attested = Checkout::capture_attested(&fixture.paths.root, &target, &[])
                        .expect("capture");
                    prop_assert_eq!(attested.tree(), &expected_tree);
                    prop_assert_eq!(
                        attested.working_file(&PathBuf::from(rel)).expect("working file"),
                        Some(body.into_bytes())
                    );
                }

                #[test]
                fn returns_superseded_when_boundary_detects_generated_root_replacement(
                    stem in "[a-z]{2,8}",
                ) {
                    let parent = tempfile::tempdir().expect("parent dir");
                    let repo = parent.path().join(format!("repo_{stem}"));
                    let moved = parent.path().join(format!("moved_{stem}"));
                    fs::create_dir_all(repo.join("src")).expect("mkdir repo");
                    prop_assert!(
                        plain_git()
                            .args(["init", "--quiet"])
                            .arg(&repo)
                            .status()
                            .expect("git init")
                            .success()
                    );
                    fs::write(repo.join(format!("src/{stem}.rs")), b"pub fn ok() {}\n")
                        .expect("write src");
                    let canonical_repo = repo.canonicalize().expect("canonical repo");
                    let shim_dir = tempfile::tempdir().expect("shim dir");
                    let real_git = resolve_real_git();
                    write_test_executable(
                        &shim_dir.path().join("git"),
                        "#!/bin/sh\nis_write_tree=0\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"write-tree\" ]; then\n    is_write_tree=1\n  fi\ndone\n\"$RTI_TEST_REAL_GIT\" \"$@\"\nstatus=$?\nif [ \"$is_write_tree\" -eq 1 ] && [ \"$status\" -eq 0 ]; then\n  mv \"$RTI_TEST_CAPTURE_ROOT\" \"$RTI_TEST_MOVED_ROOT\"\nfi\nexit \"$status\"\n",
                    )
                    .expect("write git shim");
                    let mut paths = vec![shim_dir.path().to_path_buf()];
                    let existing = env::var_os("PATH").expect("PATH must be set");
                    paths.extend(env::split_paths(&existing));
                    let joined_path = env::join_paths(paths).expect("join PATH");
                    let out = Command::new(env::current_exe().expect("test binary"))
                        .args(["--exact", PROBE, "--ignored"])
                        .env("PATH", joined_path)
                        .env("RTI_TEST_REAL_GIT", &real_git)
                        .env("RTI_TEST_CAPTURE_ROOT", &canonical_repo)
                        .env("RTI_TEST_MOVED_ROOT", &moved)
                        .output()
                        .expect("run capture_attested probe");
                    prop_assert!(
                        out.status.success(),
                        "capture_attested probe failed:\nstdout: {}\nstderr: {}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr),
                    );
                    prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
                }

                #[test]
                fn returns_incomplete_when_previous_backup_exists(
                    payload in "[a-z0-9]{1,8}",
                    seed_stem in "[a-z]{2,8}",
                ) {
                    use std::slice;

                    let fixture = Fixture::create();
                    let target = fixture.paths.root.join("target");
                    let bad_seed = PathBuf::from(format!("{seed_stem}.rs"));
                    let seed_err = Checkout::capture_attested(
                        &fixture.paths.root,
                        &target,
                        slice::from_ref(&bad_seed),
                    )
                    .expect_err("invalid seed must fail capture");
                    prop_assert_eq!(
                        seed_err,
                        CheckoutFailure::Incomplete(format!(
                            "unexpected regression seed path {seed_stem}.rs"
                        ))
                    );

                    let state = fixture.paths.root.join("target/verus-mutants");
                    fs::create_dir_all(&state).expect("mkdir state");
                    fs::write(state.join("in-place-original.json"), payload.as_bytes())
                        .expect("backup file");
                    let err = Checkout::capture_attested(&fixture.paths.root, &target, &[])
                        .expect_err("existing backup must fail capture");
                    prop_assert_eq!(
                        err,
                        CheckoutFailure::Incomplete(format!(
                            "previous mutation backup requires recovery at {}/in-place-original.json",
                            state.display()
                        ))
                    );
                }
            }
        }
    }

    /// Check the explicit rustc output rule across path and content combinations.
    mod validate_rustc_inputs {
        use crate::checkout::test_support::cases;
        use proptest::{collection::vec, num::u8::ANY};
        proptest::proptest! {
            #![proptest_config(cases(16))]
            #[test]
            fn accepts_only_the_captured_files_and_bytes(name in "source_[a-z ]{0,12}", bytes in vec(ANY,0..32)) {
                super::super::test_support::check_artifact(&name,&bytes);
            }
        }
    }

    /// Test compiler-input identity across path and content combinations.
    mod validate_test_inputs {
        use crate::checkout::test_support::cases;
        use proptest::{collection::vec, num::u8::ANY};
        proptest::proptest! {
            #![proptest_config(cases(16))]
            #[test]
            fn accepts_only_the_captured_files_and_bytes(name in "source_[a-z ]{0,12}", bytes in vec(ANY,0..32)) {
                super::super::test_support::check_artifact(&name,&bytes);
            }
        }
    }

    mod git_command {
        #![expect(
            clippy::expect_used,
            reason = "independent git init and git_command execution must succeed"
        )]
        use super::super::git_command;
        use crate::checkout::test_support::cases;
        use crate::test_support::plain_git;
        use proptest::prelude::*;
        use std::ffi::OsStr;
        use std::fs;

        proptest! {
            #![proptest_config(cases(3))]
            #[test]
            fn configures_flags_env_and_work_tree_for_generated_repo_dir(
                repo_name in "repo_[a-z]{1,8}",
            ) {
                let dir = tempfile::tempdir().expect("tempdir");
                let repo = dir.path().join(&repo_name);
                fs::create_dir_all(&repo).expect("mkdir repo");
                let init = plain_git()
                    .args(["init", "-q"])
                    .arg(&repo)
                    .status()
                    .expect("plain git init");
                prop_assert!(init.success());

                let mut cmd = git_command(&repo);
                let args: Vec<&OsStr> = cmd.get_args().collect();
                prop_assert_eq!(
                    args,
                    vec![
                        OsStr::new("--no-replace-objects"),
                        OsStr::new("-C"),
                        repo.as_os_str(),
                    ]
                );
                let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
                prop_assert!(envs.contains(&(OsStr::new("GIT_DIR"), None)));
                prop_assert!(envs.contains(&(OsStr::new("GIT_WORK_TREE"), None)));
                prop_assert!(envs.contains(&(
                    OsStr::new("GIT_OPTIONAL_LOCKS"),
                    Some(OsStr::new("0")),
                )));

                let output = cmd
                    .args(["rev-parse", "--show-toplevel"])
                    .output()
                    .expect("run git_command");
                prop_assert!(output.status.success());
                let reported = String::from_utf8(output.stdout).expect("utf8");
                prop_assert_eq!(
                    fs::canonicalize(reported.trim()).expect("canonical reported"),
                    repo.canonicalize().expect("canonical repo")
                );
            }
        }
    }

    mod hash_file {
        #![expect(
            clippy::expect_used,
            reason = "hash_file and independent git hash-object must succeed"
        )]
        use super::super::hash_file;
        use crate::checkout::test_support::{Fixture, cases};
        use crate::test_support::plain_git;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(cases(3))]
            #[test]
            fn matches_independent_git_hash_object_and_distinguishes_edits(
                body in "[a-z0-9]{0,20}",
            ) {
                let fixture = Fixture::create();
                let path = fixture.paths.root.join("sample.txt");
                fixture.write("sample.txt", body.as_bytes());
                let actual = hash_file(&fixture.paths.root, &path).expect("hash_file");
                let expected_out = plain_git()
                    .current_dir(&fixture.paths.root)
                    .args(["hash-object", "--"])
                    .arg(&path)
                    .output()
                    .expect("plain git hash-object");
                prop_assert!(expected_out.status.success());
                let expected = String::from_utf8(expected_out.stdout).expect("utf8");
                prop_assert_eq!(actual.as_inner(), expected.trim());

                fixture.write("sample.txt", format!("{body}!").as_bytes());
                let altered = hash_file(&fixture.paths.root, &path).expect("hash altered");
                prop_assert_ne!(altered, actual);
            }
        }
    }

    mod hash_files {
        #![expect(
            clippy::expect_used,
            reason = "hash_files and independent git hash-object must succeed"
        )]
        use super::super::hash_files;
        use crate::checkout::test_support::{Fixture, cases};
        use crate::test_support::plain_git;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(cases(3))]
            #[test]
            fn matches_independent_git_hash_object_for_each_file(
                first in "[a-z0-9]{0,12}",
                second in "[a-z0-9]{0,12}",
            ) {
                let fixture = Fixture::create();
                let first_path = fixture.paths.root.join("a.txt");
                let second_path = fixture.paths.root.join("b.txt");
                fixture.write("a.txt", first.as_bytes());
                fixture.write("b.txt", second.as_bytes());
                let batch =
                    hash_files(&fixture.paths.root, &[first_path.clone(), second_path.clone()])
                        .expect("batch");
                let mut expected = Vec::new();
                for path in [&first_path, &second_path] {
                    let out = plain_git()
                        .current_dir(&fixture.paths.root)
                        .args(["hash-object", "--"])
                        .arg(path)
                        .output()
                        .expect("plain git hash-object");
                    prop_assert!(out.status.success());
                    expected.push(String::from_utf8(out.stdout).expect("utf8").trim().to_owned());
                }
                let actual: Vec<String> =
                    batch.into_iter().map(|oid| oid.as_inner().to_owned()).collect();
                prop_assert_eq!(actual, expected);
            }
        }
    }

    mod validate_checkout_file {
        #![expect(
            clippy::expect_used,
            reason = "captured file validation fixture must succeed"
        )]
        use super::super::{CheckoutError, git, validate_checkout_file};
        use crate::checkout::test_support::{Fixture, cases};
        use crate::test_support::plain_git;
        use proptest::prelude::*;
        use std::os::unix::fs::symlink;

        proptest! {
            #![proptest_config(cases(2))]
            #[test]
            fn accepts_exact_captured_blob_and_rejects_tampered_bytes(
                stem in "[a-z]{2,8}",
                body in "[a-z0-9]{1,16}",
            ) {
                let fixture = Fixture::create();
                let rel_str = format!("src/{stem}.txt");
                fixture.write(&rel_str, body.as_bytes());
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let full = fixture.paths.root.join(&rel_str);
                let out = plain_git()
                    .current_dir(&fixture.paths.root)
                    .args(["hash-object", "--"])
                    .arg(&full)
                    .output()
                    .expect("plain git hash-object");
                prop_assert!(out.status.success());
                let expected_oid = String::from_utf8(out.stdout).expect("utf8");
                let (rel, oid) =
                    validate_checkout_file(&fixture.paths.root, &tree, &full).expect("valid");
                prop_assert_eq!(rel, rel_str.as_str());
                prop_assert_eq!(oid.as_inner(), expected_oid.trim());

                fixture.write(&rel_str, format!("{body}!").as_bytes());
                let err = validate_checkout_file(&fixture.paths.root, &tree, &full)
                    .expect_err("tampered bytes rejected");
                let rejected = matches!(
                    err,
                    CheckoutError::TestInputAbsentOrChanged { path, tree: seen }
                        if path == full && seen == tree
                );
                prop_assert!(rejected);
            }

            #[test]
            fn accepts_captured_symlink_chain_and_rejects_uncaptured_second_hop(
                stem in "[a-z]{2,8}",
                body in "[a-z0-9]{1,16}",
            ) {
                let fixture = Fixture::create();
                let real_rel = format!("src/{stem}_real.txt");
                fixture.write(&real_rel, body.as_bytes());
                let real_full = fixture.paths.root.join(&real_rel);
                let hop_a = fixture.paths.root.join(format!("src/{stem}_a.txt"));
                let hop_b = fixture.paths.root.join(format!("src/{stem}_b.txt"));
                symlink(format!("{stem}_b.txt"), &hop_a).expect("hop a");
                symlink(format!("{stem}_real.txt"), &hop_b).expect("hop b");
                let unc_a = fixture.paths.root.join(format!("src/{stem}_ua.txt"));
                let unc_b = fixture.paths.root.join(format!("src/{stem}_ub.txt"));
                symlink(format!("{stem}_ub.txt"), &unc_a).expect("uncaptured hop a");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");

                let out = plain_git()
                    .current_dir(&fixture.paths.root)
                    .args(["hash-object", "--"])
                    .arg(&real_full)
                    .output()
                    .expect("plain git hash-object");
                prop_assert!(out.status.success());
                let expected_oid = String::from_utf8(out.stdout).expect("utf8");
                let (rel, oid) =
                    validate_checkout_file(&fixture.paths.root, &tree, &hop_a).expect("chain");
                prop_assert_eq!(rel, real_rel);
                prop_assert_eq!(oid.as_inner(), expected_oid.trim());

                symlink(format!("{stem}_real.txt"), &unc_b).expect("uncaptured hop b");
                let err = validate_checkout_file(&fixture.paths.root, &tree, &unc_a)
                    .expect_err("uncaptured second hop rejected");
                let rejected = matches!(
                    err,
                    CheckoutError::TestInputUncapturedSymlink { path } if path == unc_b
                );
                prop_assert!(rejected);
            }

            #[test]
            fn rejects_file_outside_checkout(stem in "[a-z]{2,8}") {
                use std::fs;

                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let external = tempfile::tempdir().expect("external dir");
                let outside_file = external.path().join(format!("{stem}.rs"));
                fs::write(&outside_file, b"outside").expect("write outside");
                let err = validate_checkout_file(&fixture.paths.root, &tree, &outside_file)
                    .expect_err("outside file must fail");
                let rejected = matches!(
                    err,
                    CheckoutError::TestInputOutsideCheckout { path, source }
                        if path == outside_file && !source.to_string().is_empty()
                );
                prop_assert!(rejected);

                let bad_tree =
                    super::super::GitTreeId::try_new("0".repeat(40)).expect("valid zero tree");
                let tree_err = validate_checkout_file(
                    &fixture.paths.root,
                    &bad_tree,
                    &fixture.paths.root.join("src/lib.rs"),
                )
                .expect_err("unknown tree must fail");
                let is_git_err = matches!(
                    tree_err,
                    CheckoutError::GitCommandFailed { command, stderr }
                        if !command.is_empty() && !stderr.is_empty()
                );
                prop_assert!(is_git_err);
            }
        }
    }

    mod validate_checkout_symlink {
        #![expect(
            clippy::expect_used,
            reason = "captured symlink validation fixture must succeed"
        )]
        use super::super::{CheckoutError, git, validate_checkout_symlink};
        use crate::checkout::test_support::{Fixture, cases};
        use proptest::prelude::*;
        use std::fs;
        use std::os::unix::fs::symlink;

        proptest! {
            #![proptest_config(cases(2))]
            #[test]
            fn accepts_captured_symlink_and_rejects_retargeted_symlink(
                link_name in "[a-z]{2,8}",
                target_name in "[a-z]{2,8}\\.txt",
            ) {
                let fixture = Fixture::create();
                fixture.write(&format!("src/{target_name}"), b"data");
                let other_name = format!("alt_{target_name}");
                fixture.write(&format!("src/{other_name}"), b"other");
                let link_rel = format!("src/{link_name}");
                let link_full = fixture.paths.root.join(&link_rel);
                symlink(&target_name, &link_full).expect("symlink");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let (rel, target) =
                    validate_checkout_symlink(&fixture.paths.root, &tree, &link_full)
                        .expect("valid symlink");
                prop_assert_eq!(rel, link_rel);
                prop_assert_eq!(target, target_name);

                fs::remove_file(&link_full).expect("remove old link");
                symlink(&other_name, &link_full).expect("retarget");
                let err = validate_checkout_symlink(&fixture.paths.root, &tree, &link_full)
                    .expect_err("retargeted symlink must fail");
                let rejected = matches!(
                    err,
                    CheckoutError::TestInputUncapturedSymlink { path } if path == link_full
                );
                prop_assert!(rejected);
            }

            #[test]
            fn accepts_captured_dangling_symlink_and_rejects_uncaptured_second_hop(
                link_name in "[a-z]{2,8}",
                missing_name in "miss_[a-z]{2,6}\\.txt",
            ) {
                let fixture = Fixture::create();
                fixture.write("src/final.txt", b"ok");
                let dangling_rel = format!("src/d_{link_name}");
                let dangling = fixture.paths.root.join(&dangling_rel);
                symlink(&missing_name, &dangling).expect("dangling symlink");
                let hop_a = fixture.paths.root.join(format!("src/a_{link_name}"));
                let hop_b = fixture.paths.root.join(format!("src/b_{link_name}"));
                symlink(format!("b_{link_name}"), &hop_a).expect("hop a");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");

                let (rel, target) =
                    validate_checkout_symlink(&fixture.paths.root, &tree, &dangling)
                        .expect("captured dangling symlink accepted");
                prop_assert_eq!(rel, dangling_rel);
                prop_assert_eq!(target, missing_name);

                symlink("final.txt", &hop_b).expect("uncaptured hop b");
                let err = validate_checkout_symlink(&fixture.paths.root, &tree, &hop_a)
                    .expect_err("uncaptured second hop rejected");
                let rejected = matches!(
                    err,
                    CheckoutError::TestInputUncapturedSymlink { path } if path == hop_b
                );
                prop_assert!(rejected);
            }

            #[test]
            fn rejects_symlink_outside_checkout(stem in "[a-z]{2,8}") {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let external = tempfile::tempdir().expect("external dir");
                let real = external.path().join(format!("{stem}.txt"));
                fs::write(&real, b"real").expect("write real");
                let outside_link = external.path().join(format!("link_{stem}.txt"));
                symlink(format!("{stem}.txt"), &outside_link).expect("symlink outside");
                let err = validate_checkout_symlink(&fixture.paths.root, &tree, &outside_link)
                    .expect_err("outside symlink must fail");
                let rejected = matches!(
                    err,
                    CheckoutError::TestInputSymlinkOutsideCheckout { path, source }
                        if path == outside_link && !source.to_string().is_empty()
                );
                prop_assert!(rejected);
            }
        }
    }

    mod validate_rustc_inputs_with_out_dirs {
        #![expect(
            clippy::expect_used,
            reason = "depfile validation fixture must initialize cleanly"
        )]
        use super::super::{CheckoutError, GitBlobId, git, validate_rustc_inputs_with_out_dirs};
        use crate::checkout::test_support::{Fixture, cases};
        use crate::test_support::plain_git;
        use proptest::prelude::*;
        use std::collections::BTreeMap;
        use std::fs;
        use std::io::ErrorKind;
        use std::os::unix::fs::symlink;

        proptest! {
            #![proptest_config(cases(2))]
            #[test]
            fn verifies_complete_map_when_out_dir_is_allowed(
                gen_name in "[a-z]{2,8}\\.rs",
                gen_body in "[a-z0-9]{1,16}",
            ) {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let out_dir = fixture.paths.root.join("target/debug/build/demo/out");
                fs::create_dir_all(&out_dir).expect("mkdir out_dir");
                let gen_file = out_dir.join(&gen_name);
                fs::write(&gen_file, gen_body.as_bytes()).expect("write gen");
                let canon_out = out_dir.canonicalize().expect("canonical out_dir");
                let canon_gen = gen_file.canonicalize().expect("canonical gen");
                let gen_hash_out = plain_git()
                    .current_dir(&fixture.paths.root)
                    .args(["hash-object", "--"])
                    .arg(&canon_gen)
                    .output()
                    .expect("plain git hash-object");
                prop_assert!(gen_hash_out.status.success());
                let gen_oid = GitBlobId::try_new(
                    String::from_utf8(gen_hash_out.stdout)
                        .expect("utf8")
                        .trim()
                        .to_owned(),
                )
                .expect("valid oid");

                let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
                let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
                let lib_path = fixture.paths.root.join("src/lib.rs");
                let esc_lib = lib_path.to_string_lossy().replace(' ', "\\ ");
                let esc_gen = gen_file.to_string_lossy().replace(' ', "\\ ");
                fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps");
                fs::write(
                    &depfile,
                    format!(
                        "{}: {esc_lib} {esc_gen}\n{esc_lib}:\n{esc_gen}:\n",
                        artifact.display(),
                    ),
                )
                .expect("write depfile");

                let verified = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[canon_out],
                )
                .expect("verified inputs");
                let expected = BTreeMap::from([
                    (
                        String::from("src/lib.rs"),
                        GitBlobId::try_new(String::from(
                            "ce013625030ba8dba906f756967f9e9ca394464a",
                        ))
                        .expect("valid hello oid"),
                    ),
                    (canon_gen.to_string_lossy().into_owned(), gen_oid),
                ]);
                prop_assert_eq!(verified, expected);
            }

            #[test]
            fn rejects_generated_file_when_out_dir_is_disallowed(
                gen_name in "[a-z]{2,8}\\.rs",
            ) {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let out_dir = fixture.paths.root.join("target/debug/build/demo/out");
                fs::create_dir_all(&out_dir).expect("mkdir out_dir");
                let gen_file = out_dir.join(&gen_name);
                fs::write(&gen_file, b"generated").expect("write gen");
                let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
                let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
                let lib_path = fixture.paths.root.join("src/lib.rs");
                let esc_lib = lib_path.to_string_lossy().replace(' ', "\\ ");
                let esc_gen = gen_file.to_string_lossy().replace(' ', "\\ ");
                fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps");
                fs::write(
                    &depfile,
                    format!(
                        "{}: {esc_lib} {esc_gen}\n{esc_lib}:\n{esc_gen}:\n",
                        artifact.display(),
                    ),
                )
                .expect("write depfile");

                let err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("disallowed out_dir rejected");
                let rejected = matches!(
                    err,
                    CheckoutError::TestInputAbsentOrChanged { path, tree: seen }
                        if path == gen_file && seen == tree
                );
                prop_assert!(rejected);
            }

            #[test]
            fn accepts_single_line_cargo_depfile_with_blank_lines(
                stem in "[a-z]{2,8}",
            ) {
                let fixture = Fixture::create();
                let rel = format!("src/{stem}.rs");
                fixture.write(&rel, b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let artifact = fixture.paths.root.join("target/debug/demo");
                let depfile = fixture.paths.root.join("target/debug/demo.d");
                let src_path = fixture.paths.root.join(&rel);
                let esc_src = src_path.to_string_lossy().replace(' ', "\\ ");
                fs::create_dir_all(fixture.paths.root.join("target/debug")).expect("debug");
                fs::write(
                    &depfile,
                    format!("{}: {esc_src}\n\n\n", artifact.display()),
                )
                .expect("write single dep");
                let verified = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect("single-line depfile");
                prop_assert_eq!(
                    verified,
                    BTreeMap::from([(
                        rel,
                        GitBlobId::try_new(String::from(
                            "ce013625030ba8dba906f756967f9e9ca394464a",
                        ))
                        .expect("valid hello oid"),
                    )])
                );
            }

            #[test]
            fn rejects_multi_line_depfile_without_empty_rules(
                extra in "[a-z]{2,8}",
            ) {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let artifact = fixture.paths.root.join("target/debug/demo");
                let depfile = fixture.paths.root.join("target/debug/demo.d");
                let lib_path = fixture.paths.root.join("src/lib.rs");
                let esc_lib = lib_path.to_string_lossy().replace(' ', "\\ ");
                fs::create_dir_all(fixture.paths.root.join("target/debug")).expect("debug");
                fs::write(
                    &depfile,
                    format!("{}: {esc_lib}\n{extra}\n", artifact.display()),
                )
                .expect("write bad multi-line dep");
                let err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("extra nonblank line rejected");
                let matched = matches!(
                    err,
                    CheckoutError::DepfileUnsupportedListing { artifact: seen } if seen == artifact
                );
                prop_assert!(matched);
            }

            #[test]
            fn rejects_symlinked_input_inside_allowed_out_dir(
                gen_name in "[a-z]{2,8}\\.rs",
            ) {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let out_dir = fixture.paths.root.join("target/debug/build/demo/out");
                fs::create_dir_all(&out_dir).expect("mkdir out_dir");
                let real_gen = out_dir.join(&gen_name);
                fs::write(&real_gen, b"").expect("write gen");
                let gen_link = out_dir.join(format!("link_{gen_name}"));
                symlink(&real_gen, &gen_link).expect("symlink in out_dir");
                let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
                let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
                let esc_gen_link = gen_link.to_string_lossy().replace(' ', "\\ ");
                fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps");
                fs::write(
                    &depfile,
                    format!(
                        "{}: {esc_gen_link}\n{esc_gen_link}:\n",
                        artifact.display(),
                    ),
                )
                .expect("write gen symlink dep");
                let err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[out_dir.canonicalize().expect("canon out_dir")],
                )
                .expect_err("generated symlink rejected");
                let matched = matches!(
                    err,
                    CheckoutError::GeneratedInputSymlink { path } if path == gen_link
                );
                prop_assert!(matched);
            }

            #[test]
            fn rejects_symlinked_input_inside_checkout(
                link_name in "[a-z]{2,8}\\.rs",
            ) {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let src_link = fixture.paths.root.join(format!("src/link_{link_name}"));
                symlink("lib.rs", &src_link).expect("symlink in checkout");
                let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
                let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
                let esc_src_link = src_link.to_string_lossy().replace(' ', "\\ ");
                fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps");
                fs::write(
                    &depfile,
                    format!(
                        "{}: {esc_src_link}\n{esc_src_link}:\n",
                        artifact.display(),
                    ),
                )
                .expect("write checkout symlink dep");
                let err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("checkout symlink rejected");
                let matched = matches!(
                    err,
                    CheckoutError::TestInputSymlink { path } if path == src_link
                );
                prop_assert!(matched);
            }

            #[test]
            fn rejects_unreadable_depfile(
                stem in "[a-z]{2,8}",
            ) {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let artifact = fixture.paths.root.join(format!("target/debug/deps/{stem}.rlib"));
                let depfile = fixture.paths.root.join(format!("target/debug/deps/{stem}.d"));
                let err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("missing depfile must fail");
                let matched = matches!(
                    err,
                    CheckoutError::DepfileRead { path, source } if path == depfile && source.kind() == ErrorKind::NotFound
                );
                prop_assert!(matched);
            }

            #[test]
            fn rejects_depfile_missing_rule(
                other in "[a-z]{2,8}",
            ) {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
                let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
                fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps");
                fs::write(&depfile, format!("{other}.rlib: src/lib.rs\n")).expect("write dep");
                let err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("missing rule rejected");
                let matched = matches!(
                    err,
                    CheckoutError::DepfileMissingRule { artifact: seen } if seen == artifact
                );
                prop_assert!(matched);
            }

            #[test]
            fn rejects_depfile_with_duplicate_artifact_rule(
                stem in "[a-z]{2,8}",
            ) {
                let fixture = Fixture::create();
                let rel = format!("src/{stem}.rs");
                fixture.write(&rel, b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
                let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
                let src_path = fixture.paths.root.join(&rel);
                let esc_src = src_path.to_string_lossy().replace(' ', "\\ ");
                fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps");
                fs::write(
                    &depfile,
                    format!(
                        "{}: {esc_src}\n{}: {esc_src}\n{esc_src}:\n",
                        artifact.display(),
                        artifact.display(),
                    ),
                )
                .expect("write duplicate dep");
                let err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("duplicate rule rejected");
                let matched = matches!(
                    err,
                    CheckoutError::DepfileAmbiguousRule { artifact: seen } if seen == artifact
                );
                prop_assert!(matched);
            }

            #[test]
            fn rejects_input_outside_checkout(
                stem in "[a-z]{2,8}",
            ) {
                let fixture = Fixture::create();
                fixture.write("src/lib.rs", b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let external_dir = tempfile::tempdir().expect("external dir");
                let outside_file = external_dir.path().join(format!("{stem}.rs"));
                fs::write(&outside_file, b"pub fn outside() {}\n").expect("write outside");
                let artifact = fixture.paths.root.join("target/debug/deps/demo.rlib");
                let depfile = fixture.paths.root.join("target/debug/deps/demo.d");
                let esc_outside = outside_file.to_string_lossy().replace(' ', "\\ ");
                fs::create_dir_all(fixture.paths.root.join("target/debug/deps")).expect("deps");
                fs::write(
                    &depfile,
                    format!("{}: {esc_outside}\n{esc_outside}:\n", artifact.display()),
                )
                .expect("write outside dep");
                let err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("outside checkout rejected");
                let matched = matches!(
                    err,
                    CheckoutError::TestInputOutsideCheckout { path, source } if path == outside_file && !source.to_string().is_empty()
                );
                prop_assert!(matched);
            }

            #[test]
            fn rejects_non_utf8_artifact_empty_prereq_missing_prereq_and_intermediate_symlinks(
                stem in "[a-z]{2,8}",
            ) {
                use std::ffi::OsStr;
                use std::os::unix::ffi::OsStrExt as _;
                use std::path::Path;

                let fixture = Fixture::create();
                fixture.write(&format!("src/real_{stem}/lib.rs"), b"hello\n");
                let tree = git::capture(&fixture.paths, |_, _| ()).expect("capture");
                let deps_dir = fixture.paths.root.join("target/debug/deps");
                fs::create_dir_all(&deps_dir).expect("deps");
                let artifact = deps_dir.join(format!("{stem}.rlib"));
                let depfile = deps_dir.join(format!("{stem}.d"));

                let mut bad_bytes = stem.as_bytes().to_vec();
                bad_bytes.extend_from_slice(b"\xff.rlib");
                let bad_artifact = Path::new(OsStr::from_bytes(&bad_bytes));
                let non_utf8_err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    bad_artifact,
                    &[],
                )
                .expect_err("non-utf8 output path fails");
                prop_assert!(matches!(non_utf8_err, CheckoutError::NonUtf8TestArtifact));

                fs::write(&depfile, format!("{}: \n", artifact.display())).expect("empty dep");
                let empty_err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("empty prereq list fails");
                let is_missing_rule = matches!(
                    empty_err,
                    CheckoutError::DepfileMissingRule { artifact: seen } if seen == artifact
                );
                prop_assert!(is_missing_rule);

                let missing_src = fixture.paths.root.join(format!("src/missing_{stem}.rs"));
                let esc_missing = missing_src.to_string_lossy().replace(' ', "\\ ");
                fs::write(
                    &depfile,
                    format!("{}: {esc_missing}\n{esc_missing}:\n", artifact.display()),
                )
                .expect("missing prereq dep");
                let missing_err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("missing prereq fails");
                let is_not_found = matches!(
                    missing_err,
                    CheckoutError::Io(io_err) if io_err.kind() == ErrorKind::NotFound
                );
                prop_assert!(is_not_found);

                let out_dir = fixture.paths.root.join("target/debug/build/demo/out");
                let out_real = out_dir.join(format!("real_{stem}"));
                fs::create_dir_all(&out_real).expect("out real");
                fs::write(out_real.join("gen.rs"), b"").expect("write gen");
                let out_link = out_dir.join(format!("link_{stem}"));
                symlink(format!("real_{stem}"), &out_link).expect("symlink subdir in out_dir");
                let nested_gen = out_link.join("gen.rs");
                let esc_nested_gen = nested_gen.to_string_lossy().replace(' ', "\\ ");
                fs::write(
                    &depfile,
                    format!(
                        "{}: {esc_nested_gen}\n{esc_nested_gen}:\n",
                        artifact.display(),
                    ),
                )
                .expect("nested out_dir symlink dep");
                let gen_link_err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[out_dir.canonicalize().expect("canon out_dir")],
                )
                .expect_err("intermediate out_dir symlink fails");
                let is_gen_link = matches!(
                    gen_link_err,
                    CheckoutError::GeneratedInputSymlink { path } if path == out_link
                );
                prop_assert!(is_gen_link);

                let src_link = fixture.paths.root.join(format!("src/link_{stem}"));
                symlink(format!("real_{stem}"), &src_link).expect("symlink subdir in src");
                let nested_src = src_link.join("lib.rs");
                let esc_nested_src = nested_src.to_string_lossy().replace(' ', "\\ ");
                fs::write(
                    &depfile,
                    format!(
                        "{}: {esc_nested_src}\n{esc_nested_src}:\n",
                        artifact.display(),
                    ),
                )
                .expect("nested checkout symlink dep");
                let src_link_err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("intermediate checkout symlink fails");
                let is_src_link = matches!(
                    src_link_err,
                    CheckoutError::TestInputSymlink { path } if path == src_link
                );
                prop_assert!(is_src_link);

                let esc_out_real = out_real.to_string_lossy().replace(' ', "\\ ");
                fs::write(
                    &depfile,
                    format!("{}: {esc_out_real}\n{esc_out_real}:\n", artifact.display()),
                )
                .expect("out_dir directory dep");
                let out_dir_err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &tree,
                    &depfile,
                    &artifact,
                    &[out_dir.canonicalize().expect("canon out_dir")],
                )
                .expect_err("directory inside out_dir fails git hash-object");
                let is_out_hash_err = matches!(
                    out_dir_err,
                    CheckoutError::GitCommandFailed { command, stderr }
                        if !command.is_empty() && !stderr.is_empty()
                );
                prop_assert!(is_out_hash_err);

                let real_lib = fixture.paths.root.join(format!("src/real_{stem}/lib.rs"));
                let esc_real_lib = real_lib.to_string_lossy().replace(' ', "\\ ");
                fs::write(
                    &depfile,
                    format!("{}: {esc_real_lib}\n{esc_real_lib}:\n", artifact.display()),
                )
                .expect("real lib dep");
                let bad_tree =
                    super::super::GitTreeId::try_new("0".repeat(40)).expect("valid zero tree");
                let tree_err = validate_rustc_inputs_with_out_dirs(
                    &fixture.paths.root,
                    &bad_tree,
                    &depfile,
                    &artifact,
                    &[],
                )
                .expect_err("unknown tree fails regular_input_blob");
                let is_tree_err = matches!(
                    tree_err,
                    CheckoutError::GitCommandFailed { command, stderr }
                        if !command.is_empty() && !stderr.is_empty()
                );
                prop_assert!(is_tree_err);
            }
        }
    }

    /// Property tests for `DiffContent`.
    mod diff_content {
        mod try_new {
            use super::super::super::DiffContent;
            use crate::checkout::test_support::cases;
            use proptest::{collection::vec, num::u8::ANY, option, prelude::*};

            proptest! {
                #![proptest_config(cases(32))]
                #[test]
                fn classifies_arbitrary_endpoint_byte_pairs(
                    before in option::of(vec(ANY, 0..16)),
                    after in option::of(vec(ANY, 0..16)),
                ) {
                    let expected = match (before.clone(), after.clone()) {
                        (None, None) => None,
                        (None, Some(right)) => Some(DiffContent::Added { after: right }),
                        (Some(left), None) => Some(DiffContent::Deleted { before: left }),
                        (Some(left), Some(right)) => Some(DiffContent::Modified {
                            before: left,
                            after: right,
                        }),
                    };
                    prop_assert_eq!(DiffContent::try_new(before, after), expected);
                }
            }
        }

        mod before {
            use super::super::super::DiffContent;
            use crate::checkout::test_support::cases;
            use proptest::{collection::vec, num::u8::ANY, prelude::*};

            proptest! {
                #![proptest_config(cases(32))]
                #[test]
                fn preserves_left_endpoint_bytes(
                    left in vec(ANY, 0..16),
                    right in vec(ANY, 0..16),
                ) {
                    let added = DiffContent::Added { after: right.clone() };
                    let deleted = DiffContent::Deleted { before: left.clone() };
                    let modified = DiffContent::Modified {
                        before: left.clone(),
                        after: right,
                    };
                    prop_assert_eq!(added.before(), None);
                    prop_assert_eq!(deleted.before(), Some(left.as_slice()));
                    prop_assert_eq!(modified.before(), Some(left.as_slice()));
                }
            }
        }

        mod after {
            use super::super::super::DiffContent;
            use crate::checkout::test_support::cases;
            use proptest::{collection::vec, num::u8::ANY, prelude::*};

            proptest! {
                #![proptest_config(cases(32))]
                #[test]
                fn preserves_right_endpoint_bytes(
                    left in vec(ANY, 0..16),
                    right in vec(ANY, 0..16),
                ) {
                    let deleted = DiffContent::Deleted { before: left.clone() };
                    let added = DiffContent::Added { after: right.clone() };
                    let modified = DiffContent::Modified {
                        before: left,
                        after: right.clone(),
                    };
                    prop_assert_eq!(deleted.after(), None);
                    prop_assert_eq!(added.after(), Some(right.as_slice()));
                    prop_assert_eq!(modified.after(), Some(right.as_slice()));
                }
            }
        }
    }
}
