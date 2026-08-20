//! Source-side reading from Git objects (ARCHITECTURE Sections 5
//! and 7.4).
//!
//! Discovery is pure over the text it is handed; this module is the
//! impure half that supplies it. Both sides of a resolved change are
//! trees — a commit tree, Git's empty tree, or the captured checkout
//! tree — so one uniform read serves every dispatch rule: the
//! checkout snapshot is itself a tree object, and reading working-tree
//! bytes through it means discovery sees exactly the bytes postflight
//! will re-verify.
//!
//! A path absent from a side reads as absent rather than as an error,
//! because an addition has no before side and a deletion has no after
//! side. Absence is proven by a successful exact-path tree listing.
//! Operational Git failures, malformed listings, disappearing objects,
//! and content outside UTF-8 remain typed failures; none can be weakened
//! into the same state as a legitimately missing blob.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the reading lifecycle from specification to sources"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum and slice patterns bind by reference; paired ref patterns are less readable"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible listing projection is intentionally expressed with `?`"
)]
#![expect(
    clippy::single_call_fn,
    reason = "named source-projection seams are exercised directly by their inline tests"
)]

use crate::discover::targets::{SourceReadError, Sources};
use crate::failure::FailureClass;
use crate::git::command::{
    self, GitCompletedSuccess, GitProjectionCause, Runner, output, verbatim,
};
use crate::model::repository::{ObjectId, RepositoryPath};
use alloc::collections::BTreeMap;
use core::cell::RefCell;
use core::error;
use core::fmt;
use core::iter;

/// One failure while locating or reading a source blob.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "source lookup has a closed set of Git, projection, and evidence-coherence refusals"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A Git call failed operationally.
    Git {
        /// The exact runner refusal.
        source: command::Error,
    },
    /// A successful tree listing did not match its machine-readable grammar.
    Listing {
        /// The exact canonical path being located.
        path: RepositoryPath,
        /// The rendered grammar contradiction.
        detail: String,
    },
    /// A blob proven present by the tree listing vanished before its read.
    Disappeared {
        /// The exact canonical source path.
        path: RepositoryPath,
        /// The exact listed blob identity.
        blob: ObjectId,
    },
    /// A present source retained its listing child but not its blob child.
    ListingEvidenceWithoutBlob {
        /// The exact canonical source path.
        path: RepositoryPath,
    },
    /// A present source retained its blob child but not its listing child.
    BlobEvidenceWithoutListing {
        /// The exact canonical source path.
        path: RepositoryPath,
    },
}

impl Error {
    /// The broad failure class this source-read refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Git { .. } | Self::Listing { .. } | Self::Disappeared { .. } => {
                FailureClass::Tooling
            }
            Self::ListingEvidenceWithoutBlob { .. } | Self::BlobEvidenceWithoutListing { .. } => {
                FailureClass::Internal
            }
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Git { source } => write!(f, "{source}"),
            Self::Listing { path, detail } => {
                write!(
                    f,
                    "git returned an unusable tree entry for {path}: {detail}"
                )
            }
            Self::Disappeared { path, blob } => {
                write!(f, "listed source blob {blob} for {path} could not be read")
            }
            Self::ListingEvidenceWithoutBlob { path } => write!(
                f,
                "source acquisition for {path} retained its listing child but not its blob child"
            ),
            Self::BlobEvidenceWithoutListing { path } => write!(
                f,
                "source acquisition for {path} retained its blob child but not its listing child"
            ),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided Error defaults are correct for this closed source-read refusal"
)]
impl error::Error for Error {
    #[inline]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Git { source } => Some(source),
            Self::Listing { .. }
            | Self::Disappeared { .. }
            | Self::ListingEvidenceWithoutBlob { .. }
            | Self::BlobEvidenceWithoutListing { .. } => None,
        }
    }
}

impl From<command::Error> for Error {
    #[inline]
    fn from(source: command::Error) -> Self {
        Self::Git { source }
    }
}

impl From<Error> for SourceReadError {
    #[inline]
    fn from(source: Error) -> Self {
        Self::new(source.to_string())
    }
}

/// One source value constructively paired with the exact path and successful
/// Git children that acquired it, when the runner owns completed-child evidence.
///
/// Present bytes and proven absence are disjoint from each other and from their
/// unobserved seams. Production construction remains inside this module, so a
/// caller cannot attach unrelated successful children to arbitrary source bytes
/// or construct an observed present source with only one of its two calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcquiredSource {
    /// The exact canonical path read from the source tree.
    path: RepositoryPath,
    /// The mutually exclusive present and absent acquisition states.
    state: AcquiredSourceState,
}

/// The closed set of successful source-acquisition outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AcquiredSourceState {
    /// An unobserved seam returned one UTF-8 source.
    PresentUnobserved {
        /// The exact source bytes interpreted as UTF-8.
        text: String,
    },
    /// Git proved and returned one UTF-8 blob with both causal children.
    PresentObserved {
        /// The exact source bytes interpreted as UTF-8.
        text: String,
        /// The exact successful listing child.
        listing: GitCompletedSuccess,
        /// The exact successful blob child.
        blob: Box<GitCompletedSuccess>,
    },
    /// An unobserved seam reported the exact path absent.
    AbsentUnobserved,
    /// Git proved the exact path absent from the tree.
    AbsentObserved {
        /// The exact successful listing child.
        listing: GitCompletedSuccess,
    },
}

/// The closed ordered Git-call projection for one acquired source.
///
/// Observed present source acquisition is always the listing child followed by
/// the blob child. Proven observed absence has only its listing child, while an
/// unobserved seam has no Git children to project.
#[expect(
    clippy::exhaustive_enums,
    reason = "the projection is deliberately closed over the three possible owned call sequences"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquiredSourceCalls<'source> {
    /// No Git child evidence belongs to this acquisition.
    Unobserved,
    /// Proven absence retains its exact successful listing child.
    ObservedAbsent {
        /// The exact successful `ls-tree` child.
        listing: &'source GitCompletedSuccess,
    },
    /// Present source retains both successful children in causal order.
    ObservedPresent {
        /// The exact successful `ls-tree` child.
        listing: &'source GitCompletedSuccess,
        /// The exact successful `cat-file` child.
        blob: &'source GitCompletedSuccess,
    },
}

impl<'source> AcquiredSourceCalls<'source> {
    /// Iterates over every retained Git child in causal order.
    #[inline]
    pub fn iter(self) -> impl Iterator<Item = &'source GitCompletedSuccess> {
        let calls = match self {
            Self::Unobserved => [None, None],
            Self::ObservedAbsent { listing } => [Some(listing), None],
            Self::ObservedPresent { listing, blob } => [Some(listing), Some(blob)],
        };
        calls.into_iter().flatten()
    }
}

impl AcquiredSource {
    /// The exact canonical path whose source state was acquired.
    #[inline]
    #[must_use]
    pub const fn path(&self) -> &RepositoryPath {
        &self.path
    }

    /// The acquired UTF-8 source, or `None` for proven absence.
    #[inline]
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        match &self.state {
            AcquiredSourceState::PresentUnobserved { text }
            | AcquiredSourceState::PresentObserved { text, .. } => Some(text),
            AcquiredSourceState::AbsentUnobserved | AcquiredSourceState::AbsentObserved { .. } => {
                None
            }
        }
    }

    /// The exact successful Git children that acquired this state, in causal
    /// order, when owned.
    #[inline]
    #[must_use]
    pub fn calls(&self) -> AcquiredSourceCalls<'_> {
        match &self.state {
            AcquiredSourceState::PresentUnobserved { .. }
            | AcquiredSourceState::AbsentUnobserved => AcquiredSourceCalls::Unobserved,
            AcquiredSourceState::PresentObserved { listing, blob, .. } => {
                AcquiredSourceCalls::ObservedPresent {
                    listing,
                    blob: blob.as_ref(),
                }
            }
            AcquiredSourceState::AbsentObserved { listing } => {
                AcquiredSourceCalls::ObservedAbsent { listing }
            }
        }
    }

    /// Consumes this acquisition into its source bytes or proven absence.
    #[inline]
    #[must_use]
    pub fn into_text(self) -> Option<String> {
        match self.state {
            AcquiredSourceState::PresentUnobserved { text }
            | AcquiredSourceState::PresentObserved { text, .. } => Some(text),
            AcquiredSourceState::AbsentUnobserved | AcquiredSourceState::AbsentObserved { .. } => {
                None
            }
        }
    }

    /// Adapts an unobserved source seam without granting Git-evidence
    /// construction authority.
    #[inline]
    #[must_use]
    pub(crate) fn unobserved(path: RepositoryPath, text: Option<String>) -> Self {
        match text {
            Some(source) => Self::present_unobserved(path, source),
            None => Self::absent_unobserved(path),
        }
    }

    /// Builds one path-specific observed present acquisition for owner tests
    /// without exposing production construction authority.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn observed_present_for_test(
        path: RepositoryPath,
        text: String,
        listing: GitCompletedSuccess,
        blob: GitCompletedSuccess,
    ) -> Self {
        Self::present_observed(path, text, listing, blob)
    }

    /// Builds one path-specific observed absence for owner tests without
    /// exposing production construction authority.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn observed_absent_for_test(
        path: RepositoryPath,
        listing: GitCompletedSuccess,
    ) -> Self {
        Self::absent_observed(path, listing)
    }

    /// Attaches one later projection refusal to this exact acquisition.
    #[inline]
    #[must_use]
    pub(crate) const fn refused<Cause>(self, cause: Cause) -> SourceProjectionFailure<Cause> {
        AcquiredSources::one(self).refused(cause)
    }

    /// Constructs one unobserved source blob from its acquisition boundary.
    #[inline]
    #[must_use]
    const fn present_unobserved(path: RepositoryPath, text: String) -> Self {
        Self {
            path,
            state: AcquiredSourceState::PresentUnobserved { text },
        }
    }

    /// Constructs one observed source blob from its acquisition boundary.
    #[inline]
    #[must_use]
    fn present_observed(
        path: RepositoryPath,
        text: String,
        listing: GitCompletedSuccess,
        blob: GitCompletedSuccess,
    ) -> Self {
        Self {
            path,
            state: AcquiredSourceState::PresentObserved {
                text,
                listing,
                blob: Box::new(blob),
            },
        }
    }

    /// Constructs one unobserved absence from its acquisition boundary.
    #[inline]
    #[must_use]
    const fn absent_unobserved(path: RepositoryPath) -> Self {
        Self {
            path,
            state: AcquiredSourceState::AbsentUnobserved,
        }
    }

    /// Constructs one observed proven absence from its acquisition boundary.
    #[inline]
    #[must_use]
    const fn absent_observed(path: RepositoryPath, listing: GitCompletedSuccess) -> Self {
        Self {
            path,
            state: AcquiredSourceState::AbsentObserved { listing },
        }
    }
}

/// A non-empty sequence of exact successful source acquisitions.
///
/// The first acquisition is stored separately so production construction
/// cannot represent an empty sequence. Later acquisitions preserve causal
/// order, while an identical acquisition already present in the sequence is
/// retained only once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcquiredSources {
    /// The required first successful acquisition.
    first: AcquiredSource,
    /// Every later distinct acquisition in causal order.
    rest: Vec<AcquiredSource>,
}

impl AcquiredSources {
    /// Starts one non-empty acquisition sequence.
    #[inline]
    #[must_use]
    pub(crate) const fn one(first: AcquiredSource) -> Self {
        Self {
            first,
            rest: Vec::new(),
        }
    }

    /// Appends one acquisition unless the identical acquisition is already
    /// retained.
    #[inline]
    pub(crate) fn push(&mut self, source: AcquiredSource) {
        if !self.iter().any(|retained| retained == &source) {
            self.rest.push(source);
        }
    }

    /// Every distinct acquisition in its original causal order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &AcquiredSource> {
        iter::once(&self.first).chain(self.rest.iter())
    }

    /// Returns the acquisition only when this sequence contains exactly one.
    #[inline]
    #[must_use]
    pub fn as_single(&self) -> Option<&AcquiredSource> {
        self.rest.is_empty().then_some(&self.first)
    }

    /// Attaches one later projection refusal to this exact non-empty sequence.
    #[inline]
    #[must_use]
    pub(crate) const fn refused<Cause>(self, cause: Cause) -> SourceProjectionFailure<Cause> {
        SourceProjectionFailure {
            acquisitions: self,
            cause,
        }
    }
}

/// One later source projection refusal paired with the exact non-empty
/// sequence of acquisitions that supplied its paths, bytes, or proven
/// absences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceProjectionFailure<Cause> {
    /// The exact successful source acquisitions in causal order.
    acquisitions: AcquiredSources,
    /// The later source-owned projection refusal.
    cause: Cause,
}

impl<Cause> SourceProjectionFailure<Cause> {
    /// The exact non-empty acquisitions rejected by the projection.
    #[inline]
    #[must_use]
    pub const fn acquisitions(&self) -> &AcquiredSources {
        &self.acquisitions
    }

    /// The exact later projection cause.
    #[inline]
    #[must_use]
    pub const fn cause(&self) -> &Cause {
        &self.cause
    }

    /// Separates the exact acquisitions from their later refusal.
    #[inline]
    #[must_use]
    pub fn into_parts(self) -> (AcquiredSources, Cause) {
        (self.acquisitions, self.cause)
    }
}

/// The vector that proves whether one exact path exists in a tree and, when
/// present, names its blob without treating a failed read as absence.
#[inline]
#[must_use]
pub fn ls_tree(tree: ObjectId, path: &RepositoryPath) -> [String; 6] {
    [
        "ls-tree".to_owned(),
        "-z".to_owned(),
        "--full-name".to_owned(),
        tree.to_string(),
        "--".to_owned(),
        format!(":(top,literal){path}"),
    ]
}

/// The vector that reads one path's bytes from one tree.
#[inline]
#[must_use]
pub fn cat_file(tree: ObjectId, path: &RepositoryPath) -> [String; 3] {
    [
        "cat-file".to_owned(),
        "blob".to_owned(),
        format!("{tree}:{path}"),
    ]
}

/// The vector that reads one already proven blob identity.
#[inline]
#[must_use]
fn cat_blob(blob: ObjectId) -> [String; 3] {
    ["cat-file".to_owned(), "blob".to_owned(), blob.to_string()]
}

/// Reads one path's text from one tree, or `None` when the tree does
/// not carry that path.
///
/// # Errors
///
/// Returns a typed failure when Git cannot locate or read the object, when a
/// successful listing lies outside the accepted machine-readable grammar, or
/// when a runner exposes only one of a present source's two successful
/// children.
#[inline]
pub fn read(
    runner: &dyn Runner,
    tree: ObjectId,
    path: &RepositoryPath,
) -> Result<Option<String>, Error> {
    acquire(runner, tree, path).map(AcquiredSource::into_text)
}

/// Acquires one path's present UTF-8 bytes or proven absence together with
/// every exact successful Git child that supplied that state, when owned.
///
/// # Errors
///
/// Returns a typed failure when Git cannot locate or read the object, when a
/// successful listing lies outside the accepted machine-readable grammar, or
/// when a runner exposes only one of a present source's two successful
/// children.
#[inline]
pub fn acquire(
    runner: &dyn Runner,
    tree: ObjectId,
    path: &RepositoryPath,
) -> Result<AcquiredSource, Error> {
    let result = (|| {
        let listing = output(runner, &ls_tree(tree, path)).map_err(Error::from)?;
        let listing_git = runner.completed_success();
        let Some(identity) = listed_blob(&listing, path)? else {
            return Ok(listing_git.map_or_else(
                || AcquiredSource::absent_unobserved(path.clone()),
                |listing_evidence| AcquiredSource::absent_observed(path.clone(), listing_evidence),
            ));
        };
        let source = verbatim(runner, &cat_blob(identity)).map_err(Error::from)?;
        let blob_git = runner.completed_success();
        let text = source.ok_or_else(|| Error::Disappeared {
            path: path.clone(),
            blob: identity,
        })?;
        match (listing_git, blob_git) {
            (Some(listing_evidence), Some(blob_evidence)) => Ok(AcquiredSource::present_observed(
                path.clone(),
                text,
                listing_evidence,
                blob_evidence,
            )),
            (None, None) => Ok(AcquiredSource::present_unobserved(path.clone(), text)),
            (Some(_), None) => Err(Error::ListingEvidenceWithoutBlob { path: path.clone() }),
            (None, Some(_)) => Err(Error::BlobEvidenceWithoutListing { path: path.clone() }),
        }
    })();
    observed(runner, result)
}

/// Parses one `ls-tree -z` answer into absence or one exact blob identity.
fn listed_blob(raw: &str, path: &RepositoryPath) -> Result<Option<ObjectId>, Error> {
    if raw.is_empty() {
        return Ok(None);
    }
    let record = raw.strip_suffix('\0').ok_or_else(|| Error::Listing {
        path: path.clone(),
        detail: "the entry is not NUL terminated".to_owned(),
    })?;
    if record.contains('\0') {
        return Err(Error::Listing {
            path: path.clone(),
            detail: "the exact path produced more than one entry".to_owned(),
        });
    }
    let (header, listed_path) = record.split_once('\t').ok_or_else(|| Error::Listing {
        path: path.clone(),
        detail: "the entry has no path separator".to_owned(),
    })?;
    if listed_path != path.to_string() {
        return Err(Error::Listing {
            path: path.clone(),
            detail: format!("the entry names {listed_path}"),
        });
    }
    let parts: Vec<&str> = header.split(' ').collect();
    let [mode, kind, identity] = parts.as_slice() else {
        return Err(Error::Listing {
            path: path.clone(),
            detail: "the entry header is not mode, kind, and object ID".to_owned(),
        });
    };
    if mode.len() != 6 || *kind != "blob" {
        return Err(Error::Listing {
            path: path.clone(),
            detail: format!("the entry is {mode} {kind}, not a source blob"),
        });
    }
    ObjectId::parse(identity)
        .map(Some)
        .map_err(|source| Error::Listing {
            path: path.clone(),
            detail: source.to_string(),
        })
}

/// Retains a source-read projection refusal against the exact completed Git
/// child without weakening it to a missing path.
fn observed<Value>(runner: &dyn Runner, result: Result<Value, Error>) -> Result<Value, Error> {
    if let Err(source) = &result {
        runner.observe_completed(GitProjectionCause::SourceRead {
            class: source.class(),
            detail: source.to_string(),
        });
    }
    result
}

/// One exact cached tree-path outcome.
type CachedSource = Result<AcquiredSource, Error>;

/// Every exact tree-path source observation retained for this invocation.
type SourceCache = RefCell<BTreeMap<(ObjectId, RepositoryPath), CachedSource>>;

/// The two sides of one resolved change, read from their trees.
#[derive(Debug)]
pub struct TreeSources<'runner> {
    /// The runner every read goes through.
    runner: &'runner dyn Runner,
    /// The before-side tree.
    before: ObjectId,
    /// The after-side tree.
    after: ObjectId,
    /// Every exact tree-path read, including absence and typed refusal.
    cache: SourceCache,
}

impl<'runner> TreeSources<'runner> {
    /// Reads both sides of one resolved change.
    #[inline]
    #[must_use]
    pub fn new(runner: &'runner dyn Runner, before: ObjectId, after: ObjectId) -> Self {
        Self {
            runner,
            before,
            after,
            cache: RefCell::new(BTreeMap::new()),
        }
    }

    /// The exact captured after-tree identity.
    #[inline]
    #[must_use]
    pub const fn after_tree(&self) -> ObjectId {
        self.after
    }

    /// The UTF-8 source at one path in that exact after tree.
    ///
    /// # Errors
    ///
    /// Returns the exact cached or newly observed source-read refusal.
    #[inline]
    pub fn after_source(&self, path: &RepositoryPath) -> Result<Option<String>, Error> {
        self.after_acquisition(path).map(AcquiredSource::into_text)
    }

    /// The exact cached or newly acquired historical source state.
    ///
    /// # Errors
    ///
    /// Returns the exact cached or newly observed source-read refusal.
    #[inline]
    pub fn before_acquisition(&self, path: &RepositoryPath) -> Result<AcquiredSource, Error> {
        self.cached(self.before, path)
    }

    /// The exact cached or newly acquired current source state.
    ///
    /// # Errors
    ///
    /// Returns the exact cached or newly observed source-read refusal.
    #[inline]
    pub fn after_acquisition(&self, path: &RepositoryPath) -> Result<AcquiredSource, Error> {
        self.cached(self.after, path)
    }

    /// Reads or reuses one exact tree-path result without weakening cached
    /// absence or refusal into another state.
    fn cached(&self, tree: ObjectId, path: &RepositoryPath) -> Result<AcquiredSource, Error> {
        let key = (tree, path.clone());
        if let Some(captured) = self.cache.borrow().get(&key) {
            return captured.clone();
        }
        let captured = acquire(self.runner, tree, path);
        self.cache.borrow_mut().insert(key, captured.clone());
        captured
    }
}

impl Sources for TreeSources<'_> {
    #[inline]
    fn before(&self, path: &RepositoryPath) -> Result<Option<String>, SourceReadError> {
        self.before_acquisition(path)
            .map(AcquiredSource::into_text)
            .map_err(SourceReadError::from)
    }

    #[inline]
    fn after(&self, path: &RepositoryPath) -> Result<Option<String>, SourceReadError> {
        self.after_acquisition(path)
            .map(AcquiredSource::into_text)
            .map_err(SourceReadError::from)
    }

    #[inline]
    fn acquire_before(&self, path: &RepositoryPath) -> Result<AcquiredSource, SourceReadError> {
        self.before_acquisition(path).map_err(SourceReadError::from)
    }

    #[inline]
    fn acquire_after(&self, path: &RepositoryPath) -> Result<AcquiredSource, SourceReadError> {
        self.after_acquisition(path).map_err(SourceReadError::from)
    }
}

#[cfg(test)]
/// Blob-reading tests: the text each side yields and the absences that
/// are not errors, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    mod tree_sources {
        use crate::discover::targets::Sources as _;
        use crate::git::blob::TreeSources;
        use crate::git::command::ProcessRunner;
        use crate::git::snapshot::object_id;
        use crate::model::repository::{ObjectId, RepositoryPath};
        use fixture_harness::scenario::{ALPHA_CHANGED, Linear};
        use fixture_harness::scratch::Repo;

        /// The tree object of one revision.
        fn tree(repo: &Repo, expression: &str) -> ObjectId {
            let text = repo
                .git(&["rev-parse", "--verify", &format!("{expression}^{{tree}}")])
                .expect("the tree must resolve");
            object_id(&text, "tree").expect("the tree ID must parse")
        }

        /// One canonical repository path.
        fn path(text: &str) -> RepositoryPath {
            RepositoryPath::parse(text).expect("the path must parse")
        }

        #[test]
        fn reads_a_paths_text_from_the_after_tree() {
            let linear = Linear::build().expect("the scenario must build");
            let runner = ProcessRunner::new(linear.repo.path().to_path_buf());
            let after = tree(&linear.repo, "HEAD");
            let sources = TreeSources::new(&runner, tree(&linear.repo, "HEAD^1"), after);

            let captured = (
                sources.after_tree(),
                sources.after_source(&path("alpha.txt")),
            );

            assert_eq!(captured, (after, Ok(Some(ALPHA_CHANGED.to_owned()))));
        }

        #[test]
        fn reads_a_paths_historical_text_from_the_before_tree() {
            let linear = Linear::build().expect("the scenario must build");
            let runner = ProcessRunner::new(linear.repo.path().to_path_buf());
            let sources = TreeSources::new(
                &runner,
                tree(&linear.repo, "HEAD^1"),
                tree(&linear.repo, "HEAD"),
            );

            let text = sources.before(&path("beta.txt"));

            assert_eq!(text.as_ref().map(Option::as_deref), Ok(Some("beta one\n")));
        }

        #[test]
        fn reports_a_path_absent_from_a_side_as_absent() {
            let linear = Linear::build().expect("the scenario must build");
            let runner = ProcessRunner::new(linear.repo.path().to_path_buf());
            let sources = TreeSources::new(
                &runner,
                tree(&linear.repo, "HEAD^1"),
                tree(&linear.repo, "HEAD"),
            );

            let text = sources.after(&path("beta.txt"));

            assert_eq!(text, Ok(None));
        }

        #[test]
        fn reports_an_unknown_path_as_absent() {
            let linear = Linear::build().expect("the scenario must build");
            let runner = ProcessRunner::new(linear.repo.path().to_path_buf());
            let sources = TreeSources::new(
                &runner,
                tree(&linear.repo, "HEAD"),
                tree(&linear.repo, "HEAD"),
            );

            let text = sources.after(&path("never/written.rs"));

            assert_eq!(text, Ok(None));
        }
    }

    #[expect(
        clippy::panic,
        reason = "let-else destructuring in strict source-carrier fixtures refuses by panicking"
    )]
    mod read_boundary {
        use super::super::{
            AcquiredSource, AcquiredSourceCalls, AcquiredSources, Error, TreeSources, acquire,
            cat_blob, cat_file, listed_blob, ls_tree, read,
        };
        use crate::discover::targets::{SourceReadError, Sources as _};
        use crate::failure::FailureClass;
        use crate::git::command::{Completion, Error as CommandError, GitCompletedSuccess, Runner};
        use crate::git::snapshot::object_id;
        use crate::model::repository::{ObjectId, RepositoryPath};
        use alloc::collections::VecDeque;
        use core::cell::RefCell;
        use core::error::Error as _;
        use core::num::NonZeroI32;
        #[cfg(unix)]
        use core::num::NonZeroU64;
        use proptest::collection::vec as prop_vec;
        use proptest::prelude::*;
        #[cfg(unix)]
        use std::fs;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::Path;
        #[cfg(unix)]
        use std::path::PathBuf;
        #[cfg(unix)]
        use tempfile::tempdir;

        #[cfg(unix)]
        use crate::model::repository::AbsolutePath;
        #[cfg(unix)]
        use crate::model::task::{Capture, Observation};
        #[cfg(unix)]
        use crate::process::{
            ChildRequest, ChildResult, Completion as ChildCompletion, ProcessArtifactExecutor,
            StdoutCapture,
        };

        #[derive(Debug)]
        struct Answers(RefCell<VecDeque<Result<Completion, CommandError>>>);

        /// A successful fixed reader whose current completed-child evidence
        /// follows the exact dispatched answer.
        #[cfg(unix)]
        #[derive(Debug)]
        struct EvidenceAnswers {
            /// Every ordinary Git completion and its exact successful carrier.
            answers: RefCell<VecDeque<(Completion, Option<GitCompletedSuccess>)>>,
            /// The exact ordinary call ledger.
            calls: RefCell<Vec<Vec<String>>>,
            /// The last naturally successful child.
            completed: RefCell<Option<GitCompletedSuccess>>,
        }

        #[expect(
            clippy::missing_trait_methods,
            reason = "the fixed source reader intentionally uses the runner's cancellable and evidence defaults"
        )]
        impl Runner for Answers {
            fn run(&self, _arguments: &[&str]) -> Result<Completion, CommandError> {
                self.0
                    .borrow_mut()
                    .pop_front()
                    .expect("each Git call must have an answer")
            }

            fn run_with_index(
                &self,
                _index_file: &Path,
                _arguments: &[&str],
            ) -> Result<Completion, CommandError> {
                Err(CommandError::Spawn {
                    arguments: vec!["unexpected-indexed-source-read".to_owned()],
                    detail: "source reads never use an index".to_owned(),
                })
            }
        }

        #[cfg(unix)]
        #[expect(
            clippy::missing_trait_methods,
            reason = "the evidence reader intentionally uses the runner's cancellable defaults"
        )]
        impl Runner for EvidenceAnswers {
            fn run(&self, arguments: &[&str]) -> Result<Completion, CommandError> {
                self.calls.borrow_mut().push(
                    arguments
                        .iter()
                        .map(|argument| (*argument).to_owned())
                        .collect(),
                );
                let (completion, evidence) = self
                    .answers
                    .borrow_mut()
                    .pop_front()
                    .expect("each Git call must have an evidenced answer");
                *self.completed.borrow_mut() = evidence;
                Ok(completion)
            }

            fn run_with_index(
                &self,
                _index_file: &Path,
                _arguments: &[&str],
            ) -> Result<Completion, CommandError> {
                Err(CommandError::Spawn {
                    arguments: vec!["unexpected-indexed-source-read".to_owned()],
                    detail: "source reads never use an index".to_owned(),
                })
            }

            fn completed_success(&self) -> Option<GitCompletedSuccess> {
                self.completed.borrow().clone()
            }
        }

        fn tree() -> ObjectId {
            object_id("1111111111111111111111111111111111111111", "tree")
                .expect("the fixture tree must parse")
        }

        fn path() -> RepositoryPath {
            RepositoryPath::parse("src/lib.rs").expect("the fixture path must parse")
        }

        fn blob() -> ObjectId {
            object_id("2222222222222222222222222222222222222222", "blob")
                .expect("the fixture blob must parse")
        }

        #[cfg(unix)]
        fn current_blob() -> ObjectId {
            object_id("4444444444444444444444444444444444444444", "blob")
                .expect("the current fixture blob must parse")
        }

        #[cfg(unix)]
        fn other_tree() -> ObjectId {
            object_id("3333333333333333333333333333333333333333", "tree")
                .expect("the fixture tree must parse")
        }

        /// One deterministic exact successful Git-child carrier.
        #[cfg(unix)]
        fn completed(arguments: Vec<String>, artifact_total_bytes: u64) -> GitCompletedSuccess {
            let directory = tempdir().expect("the artifact authority must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the artifact authority must be owner-only");
            let root = AbsolutePath::parse(
                directory
                    .path()
                    .to_str()
                    .expect("the artifact authority path must be UTF-8"),
            )
            .expect("the artifact authority path must parse");
            let limit = NonZeroU64::new(1024).expect("the artifact limit must be nonzero");
            let executor =
                ProcessArtifactExecutor::new(root, limit).expect("the artifact root must open");
            let output =
                RepositoryPath::parse("git/stdout").expect("the artifact output path must parse");
            let request = executor.request(
                ChildRequest {
                    program: "git".to_owned(),
                    arguments: arguments.clone(),
                    directory: PathBuf::from("/workspace"),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                output,
                limit,
            );
            GitCompletedSuccess::for_test(
                None,
                arguments,
                request,
                ChildResult {
                    completion: ChildCompletion::Succeeded,
                    observation: Observation::captured(Capture::empty(), Capture::empty()),
                },
                artifact_total_bytes,
            )
        }

        fn success(stdout: &str) -> Completion {
            Completion::Succeeded {
                stdout: stdout.to_owned(),
            }
        }

        #[test]
        fn composes_literal_top_level_lookup_and_blob_read_vectors() {
            assert_eq!(
                ls_tree(tree(), &path()),
                [
                    "ls-tree",
                    "-z",
                    "--full-name",
                    "1111111111111111111111111111111111111111",
                    "--",
                    ":(top,literal)src/lib.rs",
                ]
                .map(str::to_owned)
            );
            assert_eq!(
                cat_file(tree(), &path()),
                [
                    "cat-file".to_owned(),
                    "blob".to_owned(),
                    "1111111111111111111111111111111111111111:src/lib.rs".to_owned(),
                ]
            );
            assert_eq!(
                cat_blob(blob()),
                [
                    "cat-file".to_owned(),
                    "blob".to_owned(),
                    "2222222222222222222222222222222222222222".to_owned(),
                ]
            );
        }

        #[test]
        fn source_projection_separates_its_exact_acquisition_and_cause() {
            let acquisition = AcquiredSource::unobserved(path(), Some("fn value() {}".to_owned()));

            let projection = acquisition.clone().refused("did not parse");
            let observed = (
                projection
                    .acquisitions()
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>(),
                *projection.cause(),
                projection.into_parts(),
            );
            let expected_sources = AcquiredSources::one(acquisition.clone());

            assert_eq!(
                observed,
                (
                    vec![acquisition],
                    "did not parse",
                    (expected_sources, "did not parse"),
                )
            );
        }

        #[test]
        fn acquired_sources_preserve_order_and_deduplicate_only_identical_values() {
            let first = AcquiredSource::unobserved(path(), Some("fn first() {}".to_owned()));
            let changed = AcquiredSource::unobserved(path(), Some("fn changed() {}".to_owned()));
            let other_path =
                RepositoryPath::parse("src/other.rs").expect("the other fixture path must parse");
            let absent = AcquiredSource::unobserved(other_path, None);
            let mut sources = AcquiredSources::one(first.clone());

            sources.push(first.clone());
            sources.push(changed.clone());
            sources.push(absent.clone());
            sources.push(changed.clone());

            assert_eq!(
                sources.iter().cloned().collect::<Vec<_>>(),
                vec![first, changed, absent]
            );
        }

        #[test]
        fn unobserved_present_and_absent_sources_expose_no_git_calls() {
            let present = AcquiredSource::unobserved(path(), Some("fn value() {}".to_owned()));
            let absent = AcquiredSource::unobserved(path(), None);

            assert_eq!(present.text(), Some("fn value() {}"));
            assert_eq!(present.calls(), AcquiredSourceCalls::Unobserved);
            assert_eq!(present.calls().iter().count(), 0);
            assert_eq!(absent.text(), None);
            assert_eq!(absent.calls(), AcquiredSourceCalls::Unobserved);
            assert_eq!(absent.calls().iter().count(), 0);
        }

        #[cfg(unix)]
        #[test]
        fn observed_absence_retains_its_exact_successful_listing() {
            let arguments = ls_tree(tree(), &path()).to_vec();
            let evidence = completed(arguments.clone(), 0);

            let acquisition = AcquiredSource::observed_absent_for_test(path(), evidence);

            assert_eq!(acquisition.path(), &path());
            assert_eq!(acquisition.text(), None);
            let AcquiredSourceCalls::ObservedAbsent { listing } = acquisition.calls() else {
                panic!("the observed absence must retain exactly its listing child");
            };
            assert_eq!(listing.arguments(), arguments);
        }

        #[cfg(unix)]
        #[test]
        fn observed_present_source_retains_listing_then_blob() {
            let listing_arguments = ls_tree(tree(), &path()).to_vec();
            let blob_arguments = cat_blob(blob()).to_vec();
            let acquisition = AcquiredSource::observed_present_for_test(
                path(),
                "fn value() {}".to_owned(),
                completed(listing_arguments.clone(), 72),
                completed(blob_arguments.clone(), 13),
            );

            assert_eq!(acquisition.path(), &path());
            assert_eq!(acquisition.text(), Some("fn value() {}"));
            assert_eq!(
                acquisition
                    .calls()
                    .iter()
                    .map(GitCompletedSuccess::arguments)
                    .collect::<Vec<_>>(),
                vec![listing_arguments.as_slice(), blob_arguments.as_slice()]
            );
        }

        #[test]
        fn distinguishes_a_proven_absence_from_an_operational_listing_failure() {
            let absent = Answers(RefCell::new(vec![Ok(success(""))].into()));
            let failed = Answers(RefCell::new(
                vec![Err(CommandError::Spawn {
                    arguments: vec!["ls-tree".to_owned()],
                    detail: "git unavailable".to_owned(),
                })]
                .into(),
            ));

            assert_eq!(read(&absent, tree(), &path()), Ok(None));
            let error = read(&failed, tree(), &path())
                .expect_err("an operational listing failure is not absence");
            assert!(matches!(
                &error,
                Error::Git {
                    source: CommandError::Spawn { .. }
                }
            ));
            assert_eq!(error.class(), FailureClass::Tooling);
            assert_eq!(
                error.to_string(),
                "git ls-tree could not run: git unavailable"
            );
            assert!(error.source().is_some());
            let adapted = SourceReadError::from(error);
            assert_eq!(
                adapted.to_string(),
                "git ls-tree could not run: git unavailable"
            );
        }

        #[test]
        fn propagates_a_malformed_listing_from_the_acquisition_boundary() {
            let runner = Answers(RefCell::new(
                vec![Ok(success("100644 blob unterminated"))].into(),
            ));

            let error = read(&runner, tree(), &path())
                .expect_err("a malformed successful listing must refuse acquisition");

            assert_eq!(
                error,
                Error::Listing {
                    path: path(),
                    detail: "the entry is not NUL terminated".to_owned(),
                }
            );
        }

        #[test]
        fn propagates_an_operational_blob_read_failure() {
            let listing = concat!(
                "100644 blob 2222222222222222222222222222222222222222\t",
                "src/lib.rs\0"
            );
            let failure = CommandError::Spawn {
                arguments: cat_blob(blob()).to_vec(),
                detail: "blob reader unavailable".to_owned(),
            };
            let runner = Answers(RefCell::new(
                vec![Ok(success(listing)), Err(failure.clone())].into(),
            ));

            let error = read(&runner, tree(), &path())
                .expect_err("an operational blob failure must refuse acquisition");

            assert_eq!(error, Error::Git { source: failure });
        }

        #[test]
        fn reads_a_listed_blob_and_refuses_when_that_exact_blob_disappears() {
            let listing = concat!(
                "100644 blob 2222222222222222222222222222222222222222\t",
                "src/lib.rs\0"
            );
            let present = Answers(RefCell::new(
                vec![Ok(success(listing)), Ok(success("fn alpha() {}\n"))].into(),
            ));
            let disappeared = Answers(RefCell::new(
                vec![
                    Ok(success(listing)),
                    Ok(Completion::Refused {
                        code: NonZeroI32::MIN,
                        stderr: "missing".to_owned(),
                    }),
                ]
                .into(),
            ));

            assert_eq!(
                read(&present, tree(), &path()),
                Ok(Some("fn alpha() {}\n".to_owned()))
            );
            let error = read(&disappeared, tree(), &path())
                .expect_err("a proven-present blob may not collapse to absence");
            assert_eq!(
                error,
                Error::Disappeared {
                    path: path(),
                    blob: blob(),
                }
            );
            assert!(error.source().is_none());
            assert!(error.to_string().contains("could not be read"));
        }

        #[test]
        fn caches_present_absent_and_failed_tree_path_results_without_rereading_git() {
            let listing = concat!(
                "100644 blob 2222222222222222222222222222222222222222\t",
                "src/lib.rs\0"
            );
            let present_runner = Answers(RefCell::new(
                vec![Ok(success(listing)), Ok(success("fn alpha() {}\n"))].into(),
            ));
            let absent_runner = Answers(RefCell::new(vec![Ok(success(""))].into()));
            let failed_runner = Answers(RefCell::new(
                vec![Err(CommandError::Spawn {
                    arguments: vec!["ls-tree".to_owned()],
                    detail: "unavailable".to_owned(),
                })]
                .into(),
            ));
            let present = TreeSources::new(&present_runner, tree(), tree());
            let absent = TreeSources::new(&absent_runner, tree(), tree());
            let failed = TreeSources::new(&failed_runner, tree(), tree());

            let first_present = present.after_source(&path());
            let second_present = present.after_source(&path());
            let first_absent = absent.after_source(&path());
            let second_absent = absent.after_source(&path());
            let first_failed = failed.after_source(&path());
            let second_failed = failed.after_source(&path());

            assert_eq!(first_present, Ok(Some("fn alpha() {}\n".to_owned())));
            assert_eq!(second_present, first_present);
            assert_eq!(first_absent, Ok(None));
            assert_eq!(second_absent, first_absent);
            assert!(matches!(&first_failed, Err(Error::Git { .. })));
            assert_eq!(second_failed, first_failed);
            assert!(present_runner.0.borrow().is_empty());
            assert!(absent_runner.0.borrow().is_empty());
            assert!(failed_runner.0.borrow().is_empty());
        }

        #[cfg(unix)]
        #[test]
        fn cached_historical_source_keeps_its_own_successful_child_after_current_reads() {
            let historical_listing_text = concat!(
                "100644 blob 2222222222222222222222222222222222222222\t",
                "src/lib.rs\0"
            );
            let current_listing_text = concat!(
                "100644 blob 4444444444444444444444444444444444444444\t",
                "src/lib.rs\0"
            );
            let historical_text = "fn historical() {}\n";
            let current_text = "fn current() {}\n";
            let historical_listing = ls_tree(tree(), &path()).to_vec();
            let current_listing = ls_tree(other_tree(), &path()).to_vec();
            let historical_blob_arguments = cat_blob(blob()).to_vec();
            let current_blob_arguments = cat_blob(current_blob()).to_vec();
            let runner = EvidenceAnswers {
                answers: RefCell::new(
                    vec![
                        (
                            success(historical_listing_text),
                            Some(completed(
                                historical_listing.clone(),
                                u64::try_from(historical_listing_text.len())
                                    .expect("the historical listing length must fit"),
                            )),
                        ),
                        (
                            success(historical_text),
                            Some(completed(
                                historical_blob_arguments.clone(),
                                u64::try_from(historical_text.len())
                                    .expect("the historical source length must fit"),
                            )),
                        ),
                        (
                            success(current_listing_text),
                            Some(completed(
                                current_listing.clone(),
                                u64::try_from(current_listing_text.len())
                                    .expect("the current listing length must fit"),
                            )),
                        ),
                        (
                            success(current_text),
                            Some(completed(
                                current_blob_arguments.clone(),
                                u64::try_from(current_text.len())
                                    .expect("the current source length must fit"),
                            )),
                        ),
                    ]
                    .into(),
                ),
                calls: RefCell::new(Vec::new()),
                completed: RefCell::new(None),
            };
            let sources = TreeSources::new(&runner, tree(), other_tree());

            let historical = sources
                .before_acquisition(&path())
                .expect("the historical source must acquire");
            let current = sources
                .acquire_after(&path())
                .expect("the current source must acquire");
            let cached_historical = sources
                .acquire_before(&path())
                .expect("the historical source must reuse its cache");

            assert_eq!(cached_historical, historical);
            assert_eq!(historical.path(), &path());
            assert_eq!(historical.text(), Some(historical_text));
            assert_eq!(
                historical
                    .calls()
                    .iter()
                    .map(GitCompletedSuccess::arguments)
                    .collect::<Vec<_>>(),
                vec![
                    historical_listing.as_slice(),
                    historical_blob_arguments.as_slice()
                ]
            );
            assert_eq!(current.path(), &path());
            assert_eq!(current.text(), Some(current_text));
            let AcquiredSourceCalls::ObservedPresent { listing, blob } = current.calls() else {
                panic!("the current source must retain both Git children");
            };
            assert_eq!(listing.arguments(), current_listing);
            assert_eq!(
                blob.artifact_total_bytes(),
                u64::try_from(current_text.len()).expect("the current source length must fit")
            );
            assert_eq!(
                *runner.calls.borrow(),
                vec![
                    historical_listing,
                    historical_blob_arguments,
                    current_listing,
                    current_blob_arguments,
                ]
            );
            assert!(runner.answers.borrow().is_empty());
        }

        #[cfg(unix)]
        #[test]
        fn cached_absence_keeps_the_exact_successful_listing_child() {
            let arguments = ls_tree(tree(), &path()).to_vec();
            let runner = EvidenceAnswers {
                answers: RefCell::new(
                    vec![(success(""), Some(completed(arguments.clone(), 0)))].into(),
                ),
                calls: RefCell::new(Vec::new()),
                completed: RefCell::new(None),
            };
            let sources = TreeSources::new(&runner, tree(), other_tree());

            let absence = sources
                .before_acquisition(&path())
                .expect("the exact path must be proven absent");
            let cached = sources
                .before_acquisition(&path())
                .expect("the absence must reuse its cache");

            assert_eq!(cached, absence);
            assert_eq!(absence.path(), &path());
            assert_eq!(absence.text(), None);
            let AcquiredSourceCalls::ObservedAbsent { listing } = absence.calls() else {
                panic!("proven absence must retain its listing child");
            };
            assert_eq!(listing.arguments(), arguments);
            assert_eq!(*runner.calls.borrow(), vec![arguments]);
            assert!(runner.answers.borrow().is_empty());
        }

        #[cfg(unix)]
        #[test]
        fn refuses_present_source_with_listing_evidence_but_no_blob_evidence() {
            let listing_text = concat!(
                "100644 blob 2222222222222222222222222222222222222222\t",
                "src/lib.rs\0"
            );
            let listing_arguments = ls_tree(tree(), &path()).to_vec();
            let blob_arguments = cat_blob(blob()).to_vec();
            let runner = EvidenceAnswers {
                answers: RefCell::new(
                    vec![
                        (
                            success(listing_text),
                            Some(completed(listing_arguments.clone(), 72)),
                        ),
                        (success("fn value() {}"), None),
                    ]
                    .into(),
                ),
                calls: RefCell::new(Vec::new()),
                completed: RefCell::new(None),
            };

            let error = acquire(&runner, tree(), &path())
                .expect_err("one of two present-source children must not be accepted");

            assert_eq!(error, Error::ListingEvidenceWithoutBlob { path: path() });
            assert_eq!(error.class(), FailureClass::Internal);
            assert_eq!(
                *runner.calls.borrow(),
                vec![listing_arguments, blob_arguments]
            );
            assert!(runner.answers.borrow().is_empty());
        }

        #[cfg(unix)]
        #[test]
        fn refuses_present_source_with_blob_evidence_but_no_listing_evidence() {
            let listing_text = concat!(
                "100644 blob 2222222222222222222222222222222222222222\t",
                "src/lib.rs\0"
            );
            let listing_arguments = ls_tree(tree(), &path()).to_vec();
            let blob_arguments = cat_blob(blob()).to_vec();
            let runner = EvidenceAnswers {
                answers: RefCell::new(
                    vec![
                        (success(listing_text), None),
                        (
                            success("fn value() {}"),
                            Some(completed(blob_arguments.clone(), 13)),
                        ),
                    ]
                    .into(),
                ),
                calls: RefCell::new(Vec::new()),
                completed: RefCell::new(None),
            };

            let error = acquire(&runner, tree(), &path())
                .expect_err("one of two present-source children must not be accepted");

            assert_eq!(error, Error::BlobEvidenceWithoutListing { path: path() });
            assert_eq!(error.class(), FailureClass::Internal);
            assert_eq!(
                *runner.calls.borrow(),
                vec![listing_arguments, blob_arguments]
            );
            assert!(runner.answers.borrow().is_empty());
        }

        #[test]
        fn refuses_every_malformed_completed_tree_listing_shape() {
            let identity = "2222222222222222222222222222222222222222";
            for (raw, expected) in [
                (
                    format!("100644 blob {identity}\tsrc/lib.rs"),
                    "NUL terminated",
                ),
                (
                    format!("100644 blob {identity}\tsrc/lib.rs\0extra\0"),
                    "more than one entry",
                ),
                (format!("100644 blob {identity}\0"), "no path separator"),
                (
                    format!("100644 blob {identity}\tsrc/other.rs\0"),
                    "names src/other.rs",
                ),
                (
                    "100644 blob\tsrc/lib.rs\0".to_owned(),
                    "not mode, kind, and object ID",
                ),
                (
                    format!("10064 blob {identity}\tsrc/lib.rs\0"),
                    "not a source blob",
                ),
                (
                    format!("100644 tree {identity}\tsrc/lib.rs\0"),
                    "not a source blob",
                ),
                ("100644 blob invalid\tsrc/lib.rs\0".to_owned(), "object ID"),
            ] {
                let error = listed_blob(&raw, &path())
                    .expect_err("each generated malformed shape must refuse");
                assert!(matches!(error, Error::Listing { .. }));
                assert!(error.to_string().contains(expected), "{error}");
                assert!(error.source().is_none());
            }
        }

        proptest! {
            #[test]
            fn acquired_sources_keep_each_first_seen_value_in_causal_order(
                generated in prop_vec(u8::MIN..8, 1..32),
            ) {
                let mut values = generated.into_iter();
                let first = values
                    .next()
                    .expect("the non-empty strategy must generate a first acquisition");
                let acquisition = |value: u8| {
                    AcquiredSource::unobserved(
                        path(),
                        Some(format!("fn value_{value}() {{}}")),
                    )
                };
                let mut sources = AcquiredSources::one(acquisition(first));
                let mut expected = vec![first];

                for value in values {
                    sources.push(acquisition(value));
                    if !expected.contains(&value) {
                        expected.push(value);
                    }
                }

                let observed: Vec<String> = sources
                    .iter()
                    .map(|source| {
                        source
                            .text()
                            .expect("every generated acquisition must be present")
                            .to_owned()
                    })
                    .collect();
                let expected_texts: Vec<String> = expected
                    .into_iter()
                    .map(|value| format!("fn value_{value}() {{}}"))
                    .collect();

                prop_assert_eq!(observed, expected_texts);
            }

            #[test]
            fn every_nonempty_unterminated_listing_is_malformed(raw in "[^\\x00]+") {
                let malformed = matches!(
                    listed_blob(&raw, &path()),
                    Err(Error::Listing { .. })
                );
                prop_assert!(malformed);
            }
        }
    }
}
