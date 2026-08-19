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
use crate::git::command::{self, GitProjectionCause, Runner, output, verbatim};
use crate::model::repository::{ObjectId, RepositoryPath};
use alloc::collections::BTreeMap;
use core::cell::RefCell;
use core::error;
use core::fmt;

/// One failure while locating or reading a source blob.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "source lookup either fails at Git or rejects one completed listing"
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
}

impl Error {
    /// Every source-read refusal is an external-tool failure.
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
            Self::Listing { .. } | Self::Disappeared { .. } => None,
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
/// Returns a typed failure when Git cannot locate or read the object, or when
/// a successful listing lies outside the accepted machine-readable grammar.
#[inline]
pub fn read(
    runner: &dyn Runner,
    tree: ObjectId,
    path: &RepositoryPath,
) -> Result<Option<String>, Error> {
    let result = output(runner, &ls_tree(tree, path))
        .map_err(Error::from)
        .and_then(|listing| listed_blob(&listing, path))
        .and_then(|blob| {
            blob.map_or(Ok(None), |identity| {
                verbatim(runner, &cat_blob(identity))
                    .map_err(Error::from)
                    .and_then(|source| {
                        source.ok_or_else(|| Error::Disappeared {
                            path: path.clone(),
                            blob: identity,
                        })
                    })
                    .map(Some)
            })
        });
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
type CachedSource = Result<Option<String>, Error>;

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
        self.cached(self.after, path)
    }

    /// Reads or reuses one exact tree-path result without weakening cached
    /// absence or refusal into another state.
    fn cached(&self, tree: ObjectId, path: &RepositoryPath) -> Result<Option<String>, Error> {
        let key = (tree, path.clone());
        if let Some(captured) = self.cache.borrow().get(&key) {
            return captured.clone();
        }
        let captured = read(self.runner, tree, path);
        self.cache.borrow_mut().insert(key, captured.clone());
        captured
    }
}

impl Sources for TreeSources<'_> {
    #[inline]
    fn before(&self, path: &RepositoryPath) -> Result<Option<String>, SourceReadError> {
        self.cached(self.before, path)
            .map_err(SourceReadError::from)
    }

    #[inline]
    fn after(&self, path: &RepositoryPath) -> Result<Option<String>, SourceReadError> {
        self.cached(self.after, path).map_err(SourceReadError::from)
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

    mod read_boundary {
        use super::super::{Error, TreeSources, cat_blob, cat_file, listed_blob, ls_tree, read};
        use crate::discover::targets::SourceReadError;
        use crate::failure::FailureClass;
        use crate::git::command::{Completion, Error as CommandError, Runner};
        use crate::git::snapshot::object_id;
        use crate::model::repository::{ObjectId, RepositoryPath};
        use alloc::collections::VecDeque;
        use core::cell::RefCell;
        use core::error::Error as _;
        use core::num::NonZeroI32;
        use proptest::prelude::*;
        use std::path::Path;

        #[derive(Debug)]
        struct Answers(RefCell<VecDeque<Result<Completion, CommandError>>>);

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
