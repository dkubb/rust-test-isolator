//! Deterministic Git selector scenarios.
//!
//! Each scenario builds one scratch repository shape the selector proof
//! spike needs (PLAN Stage 0.3; ARCHITECTURE Section 15 blockers 1 and
//! 12): linear history with a modify/delete/rename/add commit, a
//! first-parent merge, a lone root commit, and a fork with an unmerged
//! side branch. Checkout mutators then dirty a built scenario in the
//! exact ways the `HEAD` dispatch rules must distinguish: tracked
//! modification, untracked addition, ignored-only addition, and an
//! index-only change whose working-tree bytes still match `HEAD`.
//!
//! Every byte is a fixed constant so each scenario reproduces the same
//! object IDs on every machine and run.

#![expect(
    clippy::implicit_return,
    reason = "the harness uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible fixture construction is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the fixture lifecycle from shared bytes to scenarios to mutators"
)]

use crate::scratch::{Error, Repo};

/// The repository-relative path of the file every scenario commits.
pub const ALPHA_PATH: &str = "alpha.txt";

/// The committed first-version bytes of `alpha.txt`.
pub const ALPHA: &str = "alpha one\nalpha two\nalpha three\n";

/// The committed second-version bytes of `alpha.txt`: line two changes.
pub const ALPHA_CHANGED: &str = "alpha one\nalpha two changed\nalpha three\n";

/// The dirty working-tree bytes of `alpha.txt`: one appended line.
pub const ALPHA_APPENDED: &str = "alpha one\nalpha two changed\nalpha three\nalpha four\n";

/// The index-only bytes staged for `alpha.txt` and then withdrawn from
/// the working tree, so the index disagrees with both `HEAD` and the
/// checkout bytes.
pub const ALPHA_STAGED: &str = "alpha staged only\n";

/// The repository-relative path of the file the linear scenario
/// deletes.
pub const BETA_PATH: &str = "beta.txt";

/// The committed bytes of `beta.txt`.
pub const BETA: &str = "beta one\n";

/// The original repository-relative path of the file the linear
/// scenario renames.
pub const GAMMA_PATH: &str = "gamma.txt";

/// The renamed repository-relative path of `gamma.txt`; the bytes do
/// not change, so Git reports a pure rename.
pub const GAMMA_MOVED_PATH: &str = "moved/gamma.txt";

/// The committed bytes of `gamma.txt` before and after its rename.
pub const GAMMA: &str = "gamma one\n";

/// The original repository-relative path of the file the rewritten
/// scenario renames while changing its bytes.
pub const EPSILON_PATH: &str = "epsilon.txt";

/// The renamed repository-relative path of `epsilon.txt`; the bytes
/// also change, so Git reports a scored rename below `100`.
pub const EPSILON_MOVED_PATH: &str = "moved/epsilon.txt";

/// The committed first-version bytes of `epsilon.txt`.
pub const EPSILON: &str = "epsilon one\nepsilon two\nepsilon three\nepsilon four\nepsilon five\n\
                           epsilon six\nepsilon seven\nepsilon eight\n";

/// The committed renamed-version bytes of `epsilon.txt`: line eight
/// changes, keeping the similarity high enough for rename detection.
pub const EPSILON_CHANGED: &str = "epsilon one\nepsilon two\nepsilon three\nepsilon four\n\
                                   epsilon five\nepsilon six\nepsilon seven\n\
                                   epsilon eight changed\n";

/// The repository-relative path of the file the linear scenario adds
/// in its second commit.
pub const DELTA_PATH: &str = "delta.txt";

/// The committed bytes of `delta.txt`.
pub const DELTA: &str = "delta one\n";

/// The committed `.gitignore` bytes: exactly one ignored path.
pub const IGNORE_RULES: &str = "ignored.txt\n";

/// The repository-relative path the committed ignore rules cover.
pub const IGNORED_PATH: &str = "ignored.txt";

/// The bytes written to the ignored path by [`add_ignored`].
pub const IGNORED: &str = "ignored one\n";

/// The repository-relative path [`add_untracked`] creates.
pub const UNTRACKED_PATH: &str = "untracked.txt";

/// The bytes written to the untracked path by [`add_untracked`].
pub const UNTRACKED: &str = "untracked one\n";

/// The repository-relative path the merge and fork branches add.
pub const FEATURE_PATH: &str = "feature.txt";

/// The committed bytes of `feature.txt`.
pub const FEATURE: &str = "feature one\n";

/// Linear history with every ordinary change kind.
///
/// A first commit adds `.gitignore`, `alpha.txt`, `beta.txt`, and
/// `gamma.txt`; a second commit modifies `alpha.txt`, deletes
/// `beta.txt`, renames `gamma.txt` to `moved/gamma.txt` without
/// changing its bytes, and adds `delta.txt`.
#[expect(
    clippy::exhaustive_structs,
    reason = "the scenario is exactly its repository and pinned commits; the fields are the fixture contract"
)]
#[derive(Debug)]
pub struct Linear {
    /// The scratch repository holding the scenario.
    pub repo: Repo,
    /// The object ID of the first commit.
    pub first: String,
    /// The object ID of the second commit, the scenario's `HEAD`.
    pub second: String,
}

impl Linear {
    /// Builds the scenario.
    ///
    /// # Errors
    ///
    /// Returns an error when a fixture file or Git operation fails.
    #[inline]
    pub fn build() -> Result<Self, Error> {
        let repo = Repo::init()?;
        repo.write_file(".gitignore", IGNORE_RULES)?;
        repo.write_file(ALPHA_PATH, ALPHA)?;
        repo.write_file(BETA_PATH, BETA)?;
        repo.write_file(GAMMA_PATH, GAMMA)?;
        let first = repo.commit_all("Add the linear base files")?;
        repo.write_file(ALPHA_PATH, ALPHA_CHANGED)?;
        repo.write_file(GAMMA_MOVED_PATH, GAMMA)?;
        repo.git(&["rm", "--quiet", BETA_PATH, GAMMA_PATH])?;
        repo.write_file(DELTA_PATH, DELTA)?;
        let second = repo.commit_all("Change, delete, rename, and add files")?;
        Ok(Self {
            repo,
            first,
            second,
        })
    }
}

/// A rename with modification.
///
/// A first commit adds `epsilon.txt`; a second commit renames it to
/// `moved/epsilon.txt` while changing line eight, so Git reports a
/// scored rename below `100` that carries content hunks.
#[expect(
    clippy::exhaustive_structs,
    reason = "the scenario is exactly its repository and pinned commits; the fields are the fixture contract"
)]
#[derive(Debug)]
pub struct Rewritten {
    /// The scratch repository holding the scenario.
    pub repo: Repo,
    /// The object ID of the first commit.
    pub first: String,
    /// The object ID of the second commit, the scenario's `HEAD`.
    pub second: String,
}

impl Rewritten {
    /// Builds the scenario.
    ///
    /// # Errors
    ///
    /// Returns an error when a fixture file or Git operation fails.
    #[inline]
    pub fn build() -> Result<Self, Error> {
        let repo = Repo::init()?;
        repo.write_file(EPSILON_PATH, EPSILON)?;
        let first = repo.commit_all("Add the rewrite base file")?;
        repo.write_file(EPSILON_MOVED_PATH, EPSILON_CHANGED)?;
        repo.git(&["rm", "--quiet", EPSILON_PATH])?;
        let second = repo.commit_all("Rename and change the file")?;
        Ok(Self {
            repo,
            first,
            second,
        })
    }
}

/// A first-parent merge.
///
/// `main` holds a base commit and an `ours` commit changing
/// `alpha.txt`; a `feature` branch from the base adds `feature.txt`
/// in a `theirs` commit; `HEAD` is the no-fast-forward merge of
/// `feature` into `main`, with `ours` as parent one and `theirs` as
/// parent two.
#[expect(
    clippy::exhaustive_structs,
    reason = "the scenario is exactly its repository and pinned commits; the fields are the fixture contract"
)]
#[derive(Debug)]
pub struct Merged {
    /// The scratch repository holding the scenario.
    pub repo: Repo,
    /// The object ID of the shared base commit.
    pub base: String,
    /// The object ID of the merge's first parent on `main`.
    pub ours: String,
    /// The object ID of the merge's second parent on `feature`.
    pub theirs: String,
    /// The object ID of the merge commit, the scenario's `HEAD`.
    pub merge: String,
}

impl Merged {
    /// Builds the scenario.
    ///
    /// # Errors
    ///
    /// Returns an error when a fixture file or Git operation fails.
    #[inline]
    pub fn build() -> Result<Self, Error> {
        let repo = Repo::init()?;
        repo.write_file(ALPHA_PATH, ALPHA)?;
        let base = repo.commit_all("Add the merge base")?;
        repo.git(&["checkout", "--quiet", "-b", "feature"])?;
        repo.write_file(FEATURE_PATH, FEATURE)?;
        let theirs = repo.commit_all("Add the feature file")?;
        repo.git(&["checkout", "--quiet", "main"])?;
        repo.write_file(ALPHA_PATH, ALPHA_CHANGED)?;
        let ours = repo.commit_all("Change alpha on main")?;
        repo.git(&[
            "merge",
            "--quiet",
            "--no-ff",
            "--message",
            "Merge the feature branch",
            "feature",
        ])?;
        let merge = repo.head_id()?;
        Ok(Self {
            repo,
            base,
            ours,
            theirs,
            merge,
        })
    }
}

/// A lone root commit adding `alpha.txt`; `HEAD` has no parent.
#[expect(
    clippy::exhaustive_structs,
    reason = "the scenario is exactly its repository and pinned commits; the fields are the fixture contract"
)]
#[derive(Debug)]
pub struct Rooted {
    /// The scratch repository holding the scenario.
    pub repo: Repo,
    /// The object ID of the root commit, the scenario's `HEAD`.
    pub root: String,
}

impl Rooted {
    /// Builds the scenario.
    ///
    /// # Errors
    ///
    /// Returns an error when a fixture file or Git operation fails.
    #[inline]
    pub fn build() -> Result<Self, Error> {
        let repo = Repo::init()?;
        repo.write_file(ALPHA_PATH, ALPHA)?;
        let root = repo.commit_all("Add the root file")?;
        Ok(Self { repo, root })
    }
}

/// A fork: `main` holds a first and second commit, while an unmerged
/// `side` branch from the first commit adds `feature.txt`. The side
/// tip is a valid commit that is not an ancestor of `HEAD`.
#[expect(
    clippy::exhaustive_structs,
    reason = "the scenario is exactly its repository and pinned commits; the fields are the fixture contract"
)]
#[derive(Debug)]
pub struct Forked {
    /// The scratch repository holding the scenario.
    pub repo: Repo,
    /// The object ID of the shared first commit.
    pub first: String,
    /// The object ID of the second commit on `main`, the scenario's
    /// `HEAD`.
    pub second: String,
    /// The object ID of the unmerged side-branch tip.
    pub side: String,
}

impl Forked {
    /// Builds the scenario.
    ///
    /// # Errors
    ///
    /// Returns an error when a fixture file or Git operation fails.
    #[inline]
    pub fn build() -> Result<Self, Error> {
        let repo = Repo::init()?;
        repo.write_file(ALPHA_PATH, ALPHA)?;
        let first = repo.commit_all("Add the fork base")?;
        repo.git(&["checkout", "--quiet", "-b", "side"])?;
        repo.write_file(FEATURE_PATH, FEATURE)?;
        let side = repo.commit_all("Add the side file")?;
        repo.git(&["checkout", "--quiet", "main"])?;
        repo.write_file(ALPHA_PATH, ALPHA_CHANGED)?;
        let second = repo.commit_all("Change alpha on main")?;
        Ok(Self {
            repo,
            first,
            second,
            side,
        })
    }
}

/// Appends one line to the tracked `alpha.txt` so its working-tree
/// bytes differ from `HEAD` while the index stays untouched.
///
/// The scenario's `HEAD` must already hold [`ALPHA_CHANGED`].
///
/// # Errors
///
/// Returns an error when the file cannot be written.
#[inline]
pub fn modify_tracked(repo: &Repo) -> Result<(), Error> {
    repo.write_file(ALPHA_PATH, ALPHA_APPENDED)
}

/// Creates one non-ignored untracked file.
///
/// # Errors
///
/// Returns an error when the file cannot be written.
#[inline]
pub fn add_untracked(repo: &Repo) -> Result<(), Error> {
    repo.write_file(UNTRACKED_PATH, UNTRACKED)
}

/// Creates one file matching the committed ignore rules; only
/// [`Linear`] commits those rules.
///
/// # Errors
///
/// Returns an error when the file cannot be written.
#[inline]
pub fn add_ignored(repo: &Repo) -> Result<(), Error> {
    repo.write_file(IGNORED_PATH, IGNORED)
}

/// Stages new bytes for `alpha.txt` and then restores the `HEAD`
/// bytes in the working tree, leaving an index-only change.
///
/// The index disagrees with `HEAD`, but the executed working-tree
/// bytes match `HEAD` exactly.
///
/// The scenario's `HEAD` must already hold [`ALPHA_CHANGED`].
///
/// # Errors
///
/// Returns an error when a fixture file or Git operation fails.
#[inline]
pub fn stage_index_only(repo: &Repo) -> Result<(), Error> {
    repo.write_file(ALPHA_PATH, ALPHA_STAGED)?;
    repo.git(&["add", "--", ALPHA_PATH])?;
    repo.write_file(ALPHA_PATH, ALPHA_CHANGED)
}

#[cfg(test)]
/// Scenario tests: deterministic object IDs and the exact checkout
/// states each mutator leaves behind, grouped by the item under test.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by scenario and mutator in the order the module documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {
    use super::{Forked, Linear, Merged, Rewritten, Rooted};

    /// The pinned first commit of [`Linear`]; any drift means a
    /// scenario's bytes or the harness stopped being deterministic.
    const LINEAR_FIRST: &str = "5c6c1417ba97e384c78c4517fda05dede3f4821a";

    /// The pinned second commit of [`Linear`].
    const LINEAR_SECOND: &str = "c7aa0d44f95dfcd119f967e1246c06e2f332c710";

    /// The pinned first commit of [`Rewritten`].
    const REWRITTEN_FIRST: &str = "3c41c56ded6130468da39d90372312b18e48ee6c";

    /// The pinned second commit of [`Rewritten`].
    const REWRITTEN_SECOND: &str = "88c47115c7a61cab91ae4ac73fc7b31505a0aa5c";

    /// The pinned merge commit of [`Merged`].
    const MERGED_MERGE: &str = "ad85c6ae066bc4cbf856a965545f219009740728";

    /// The pinned root commit of [`Rooted`].
    const ROOTED_ROOT: &str = "e700de6b19f5bd2c7a83cc21aee7a183eaa2a40b";

    /// The pinned main tip of [`Forked`].
    const FORKED_SECOND: &str = "a2ac3846f1fa10a587d7547b3e02bbb2da6fe350";

    /// The pinned side tip of [`Forked`].
    const FORKED_SIDE: &str = "7642a84b8cfddc5d86d7f87c2aa5c3f6aa268e61";

    mod linear {
        use super::{LINEAR_FIRST, LINEAR_SECOND, Linear};

        #[test]
        fn reproduces_the_pinned_commit_ids() {
            let linear = Linear::build().expect("the scenario must build");
            assert_eq!(
                (linear.first.as_str(), linear.second.as_str()),
                (LINEAR_FIRST, LINEAR_SECOND)
            );
        }

        #[test]
        fn leaves_head_on_the_second_commit_with_a_clean_checkout() {
            let linear = Linear::build().expect("the scenario must build");
            assert_eq!(
                linear.repo.head_id().expect("HEAD must resolve"),
                linear.second
            );
            assert_eq!(
                linear
                    .repo
                    .git(&["status", "--porcelain=v1"])
                    .expect("the status must run"),
                ""
            );
        }
    }

    mod rewritten {
        use super::{REWRITTEN_FIRST, REWRITTEN_SECOND, Rewritten};

        #[test]
        fn reproduces_the_pinned_commit_ids() {
            let rewritten = Rewritten::build().expect("the scenario must build");
            assert_eq!(
                (rewritten.first.as_str(), rewritten.second.as_str()),
                (REWRITTEN_FIRST, REWRITTEN_SECOND)
            );
        }

        #[test]
        fn reports_a_scored_rename_with_changed_bytes() {
            let rewritten = Rewritten::build().expect("the scenario must build");
            let status = rewritten
                .repo
                .git(&["diff", "--find-renames", "--name-status", "HEAD^1", "HEAD"])
                .expect("the diff must run");
            assert_eq!(status, "R080\tepsilon.txt\tmoved/epsilon.txt");
        }
    }

    mod merged {
        use super::{MERGED_MERGE, Merged};

        #[test]
        fn reproduces_the_pinned_merge_id() {
            let merged = Merged::build().expect("the scenario must build");
            assert_eq!(merged.merge, MERGED_MERGE);
        }

        #[test]
        fn orders_ours_then_theirs_as_the_merge_parents() {
            let merged = Merged::build().expect("the scenario must build");
            let parents = merged
                .repo
                .git(&["rev-parse", "HEAD^1", "HEAD^2"])
                .expect("the parents must resolve");
            assert_eq!(parents, format!("{}\n{}", merged.ours, merged.theirs));
        }
    }

    mod rooted {
        use super::{ROOTED_ROOT, Rooted};

        #[test]
        fn reproduces_the_pinned_root_id() {
            let rooted = Rooted::build().expect("the scenario must build");
            assert_eq!(rooted.root, ROOTED_ROOT);
        }

        #[test]
        fn has_no_parent_commit() {
            let rooted = Rooted::build().expect("the scenario must build");
            let count = rooted
                .repo
                .git(&["rev-list", "--count", "HEAD"])
                .expect("the count must run");
            assert_eq!(count, "1");
        }
    }

    mod forked {
        use super::{FORKED_SECOND, FORKED_SIDE, Forked};

        #[test]
        fn reproduces_the_pinned_tip_ids() {
            let forked = Forked::build().expect("the scenario must build");
            assert_eq!(
                (forked.second.as_str(), forked.side.as_str()),
                (FORKED_SECOND, FORKED_SIDE)
            );
        }

        #[test]
        fn leaves_head_on_main_with_the_side_branch_unmerged() {
            let forked = Forked::build().expect("the scenario must build");
            assert_eq!(
                forked
                    .repo
                    .git(&["symbolic-ref", "HEAD"])
                    .expect("HEAD must resolve"),
                "refs/heads/main"
            );
            let merged = forked
                .repo
                .git(&["branch", "--format=%(refname:short)", "--merged"])
                .expect("the merged listing must run");
            assert!(
                merged.lines().all(|branch| branch != "side"),
                "the side branch must stay unmerged: {merged}"
            );
        }
    }

    mod modify_tracked {
        use super::Linear;
        use crate::scenario::modify_tracked;

        #[test]
        fn dirties_only_the_tracked_working_tree() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            assert_eq!(
                linear
                    .repo
                    .git(&["status", "--porcelain=v1"])
                    .expect("the status must run"),
                " M alpha.txt"
            );
        }
    }

    mod add_untracked {
        use super::Linear;
        use crate::scenario::add_untracked;

        #[test]
        fn creates_one_non_ignored_untracked_path() {
            let linear = Linear::build().expect("the scenario must build");
            add_untracked(&linear.repo).expect("the mutation must apply");
            assert_eq!(
                linear
                    .repo
                    .git(&["status", "--porcelain=v1"])
                    .expect("the status must run"),
                "?? untracked.txt"
            );
        }
    }

    mod add_ignored {
        use super::Linear;
        use crate::scenario::add_ignored;

        #[test]
        fn leaves_the_status_clean() {
            let linear = Linear::build().expect("the scenario must build");
            add_ignored(&linear.repo).expect("the mutation must apply");
            assert_eq!(
                linear
                    .repo
                    .git(&["status", "--porcelain=v1"])
                    .expect("the status must run"),
                ""
            );
        }
    }

    mod stage_index_only {
        use super::Linear;
        use crate::scenario::stage_index_only;

        #[test]
        fn leaves_the_index_changed_and_the_working_tree_at_head_bytes() {
            let linear = Linear::build().expect("the scenario must build");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            assert_eq!(
                linear
                    .repo
                    .git(&["status", "--porcelain=v1"])
                    .expect("the status must run"),
                "MM alpha.txt"
            );
            let checkout = linear
                .repo
                .git(&["diff", "--name-only", "HEAD"])
                .expect("the diff must run");
            assert_eq!(checkout, "", "the working tree must match HEAD bytes");
        }
    }
}
