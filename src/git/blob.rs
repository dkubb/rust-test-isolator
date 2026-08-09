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
//! side. Content outside UTF-8 also reads as absent: no Rust source
//! the parser accepts can contain it, and the classification stage
//! already refuses a changed Rust path that attributes no source.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the reading lifecycle from specification to sources"
)]

use crate::discover::targets::Sources;
use crate::git::command::{Runner, verbatim};
use crate::model::repository::{ObjectId, RepositoryPath};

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

/// Reads one path's text from one tree, or `None` when the tree does
/// not carry it as UTF-8 text.
#[inline]
#[must_use]
pub fn read(runner: &dyn Runner, tree: ObjectId, path: &RepositoryPath) -> Option<String> {
    verbatim(runner, &cat_file(tree, path)).ok().flatten()
}

/// The two sides of one resolved change, read from their trees.
#[derive(Debug)]
pub struct TreeSources<'runner> {
    /// The runner every read goes through.
    runner: &'runner dyn Runner,
    /// The before-side tree.
    before: ObjectId,
    /// The after-side tree.
    after: ObjectId,
}

impl<'runner> TreeSources<'runner> {
    /// Reads both sides of one resolved change.
    #[inline]
    #[must_use]
    pub const fn new(runner: &'runner dyn Runner, before: ObjectId, after: ObjectId) -> Self {
        Self {
            runner,
            before,
            after,
        }
    }

    /// The exact captured after-tree identity.
    #[inline]
    #[must_use]
    pub const fn after_tree(&self) -> ObjectId {
        self.after
    }

    /// The UTF-8 source at one path in that exact after tree.
    #[inline]
    #[must_use]
    pub fn after_source(&self, path: &RepositoryPath) -> Option<String> {
        read(self.runner, self.after, path)
    }
}

impl Sources for TreeSources<'_> {
    #[inline]
    fn before(&self, path: &RepositoryPath) -> Option<String> {
        read(self.runner, self.before, path)
    }

    #[inline]
    fn after(&self, path: &RepositoryPath) -> Option<String> {
        read(self.runner, self.after, path)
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

            assert_eq!(captured, (after, Some(ALPHA_CHANGED.to_owned())));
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

            assert_eq!(text.as_deref(), Some("beta one\n"));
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

            assert_eq!(text, None);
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

            assert_eq!(text, None);
        }
    }
}
