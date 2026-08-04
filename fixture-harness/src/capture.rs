//! Candidate Git probe vectors and their captured behavior.
//!
//! This module records the exact argument vectors the Git selector
//! spike issues (PLAN Stage 0.3; ARCHITECTURE Section 15 blockers 1
//! and 12) and gives them thin runners over the deterministic scratch
//! spawner. The vectors are public constants and builders so the
//! ratified selector mechanics and their regression tests share one
//! recorded source of truth, and the capture tests pin what real Git
//! does with each vector — including the behaviors that motivated the
//! ratified choices, such as the worktree-versus-index probe split and
//! the non-strict `merge-base --is-ancestor` equality result.
//!
//! No probe ever passes selector text through a shell: every vector is
//! an argument list handed to the scratch spawner, which removes
//! inherited `GIT_DIR`, `GIT_WORK_TREE`, and `GIT_INDEX_FILE`
//! overrides.

#![expect(
    clippy::implicit_return,
    reason = "the harness uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible probing is intentionally expressed with `?` for readability"
)]
use crate::scratch::{Error, Repo};
use tempfile::TempDir;

/// The object ID of Git's well-known empty tree, the `before` snapshot
/// of a root `HEAD` (ARCHITECTURE Section 6.2). The capture tests
/// reproduce it from [`EMPTY_TREE_PROBE`].
pub const EMPTY_TREE_ID: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The tracked-dirtiness probe: paths whose working-tree bytes differ
/// from the `HEAD` tree.
///
/// Index-only changes whose working-tree bytes still match `HEAD`
/// produce no output, which is exactly the dispatch question of
/// ARCHITECTURE Section 6.2.
pub const TRACKED_PROBE: [&str; 4] = ["diff", "--name-only", "-z", "HEAD"];

/// The untracked probe: non-ignored untracked paths, one per record.
pub const UNTRACKED_PROBE: [&str; 4] = ["ls-files", "--others", "--exclude-standard", "-z"];

/// The index-evidence probe: paths whose index entry differs from the
/// `HEAD` tree. This is recorded for evidence only; it must not drive
/// dispatch, because the index does not supply executed source bytes.
pub const INDEX_PROBE: [&str; 5] = ["diff-index", "--cached", "--name-only", "-z", "HEAD"];

/// The empty-tree probe: hashes zero bytes as a tree object, yielding
/// [`EMPTY_TREE_ID`] without depending on a hard-coded constant.
pub const EMPTY_TREE_PROBE: [&str; 4] = ["hash-object", "-t", "tree", "/dev/null"];

/// The first snapshot step: seed an invocation-owned index file from
/// the `HEAD` tree so tracked-but-ignored paths survive the capture.
pub const SNAPSHOT_READ_TREE: [&str; 2] = ["read-tree", "HEAD"];

/// The second snapshot step: stage every tracked modification and
/// deletion and every non-ignored untracked addition into the
/// invocation-owned index, from working-tree bytes only.
pub const SNAPSHOT_ADD_ALL: [&str; 2] = ["add", "--all"];

/// The third snapshot step: write the invocation-owned index as a tree
/// object whose ID is the stable capture of the current checkout.
pub const SNAPSHOT_WRITE_TREE: [&str; 1] = ["write-tree"];

/// Builds the resolve-and-peel vector for one revision expression:
/// verify it resolves, peel it to a commit, and print the object ID.
///
/// `--end-of-options` keeps expressions from being read as options,
/// and `--quiet` turns resolution failure into a bare non-zero exit.
#[inline]
#[must_use]
pub fn peel_to_commit(expression: &str) -> [String; 5] {
    [
        "rev-parse".to_owned(),
        "--verify".to_owned(),
        "--quiet".to_owned(),
        "--end-of-options".to_owned(),
        format!("{expression}^{{commit}}"),
    ]
}

/// Builds the tree-resolution vector for one revision expression.
#[inline]
#[must_use]
pub fn tree_of(expression: &str) -> [String; 5] {
    [
        "rev-parse".to_owned(),
        "--verify".to_owned(),
        "--quiet".to_owned(),
        "--end-of-options".to_owned(),
        format!("{expression}^{{tree}}"),
    ]
}

/// Builds the ancestry probe for two resolved commit IDs. Exit zero
/// means ancestor-or-equal: Git treats a commit as its own ancestor,
/// so strict-ancestor validation needs a separate inequality check.
#[inline]
#[must_use]
pub fn is_ancestor(start: &str, end: &str) -> [String; 4] {
    [
        "merge-base".to_owned(),
        "--is-ancestor".to_owned(),
        start.to_owned(),
        end.to_owned(),
    ]
}

/// Builds the machine-readable name-status diff vector between two
/// resolved tree IDs, with rename detection and NUL-separated records.
#[inline]
#[must_use]
pub fn name_status_diff(before: &str, after: &str) -> [String; 7] {
    [
        "diff-tree".to_owned(),
        "-r".to_owned(),
        "-z".to_owned(),
        "--find-renames".to_owned(),
        "--name-status".to_owned(),
        before.to_owned(),
        after.to_owned(),
    ]
}

/// Builds the zero-context patch vector between two resolved tree IDs,
/// with rename detection; hunk headers carry the exact changed ranges.
#[inline]
#[must_use]
pub fn patch_diff(before: &str, after: &str) -> [String; 7] {
    [
        "diff-tree".to_owned(),
        "-r".to_owned(),
        "--find-renames".to_owned(),
        "--unified=0".to_owned(),
        "--patch".to_owned(),
        before.to_owned(),
        after.to_owned(),
    ]
}

/// Runs one recorded vector through the deterministic spawner and
/// returns its trimmed standard output.
///
/// # Errors
///
/// Returns an error when the command cannot run, exits non-zero, or
/// produces non-UTF-8 output.
#[inline]
pub fn run<S>(repo: &Repo, vector: &[S]) -> Result<String, Error>
where
    S: AsRef<str>,
{
    let arguments: Vec<&str> = vector.iter().map(AsRef::as_ref).collect();
    repo.git(&arguments)
}

/// Runs one recorded vector and distinguishes resolution from
/// refusal: `Some` output on a zero exit, `None` on a non-zero exit.
///
/// # Errors
///
/// Returns an error when the command cannot run or produces non-UTF-8
/// output on success.
#[inline]
pub fn probe<S>(repo: &Repo, vector: &[S]) -> Result<Option<String>, Error>
where
    S: AsRef<str>,
{
    let arguments: Vec<&str> = vector.iter().map(AsRef::as_ref).collect();
    let output = repo
        .command(&arguments)
        .output()
        .map_err(|source| Error::Git {
            detail: format!("git {arguments:?} could not run: {source}"),
        })?;
    if !output.status.success() {
        return Ok(None);
    }
    let stdout = String::from_utf8(output.stdout).map_err(|_error| Error::Git {
        detail: format!("git {arguments:?} produced non-UTF-8 output"),
    })?;
    Ok(Some(stdout.trim_end().to_owned()))
}

/// Captures the current checkout as a tree object and returns its ID:
/// seed an invocation-owned index from `HEAD`, stage the working tree
/// over it, and write the tree (ARCHITECTURE Section 15 blocker 12).
///
/// The capture reads working-tree bytes only — index-only staged
/// content never enters the snapshot — includes non-ignored untracked
/// paths as additions, excludes ignored paths, and leaves the real
/// index untouched. Identical checkout bytes reproduce the identical
/// tree ID, so re-running the capture at postflight detects drift.
///
/// # Errors
///
/// Returns an error when the temporary index root cannot be created or
/// a snapshot step fails.
#[inline]
pub fn snapshot_tree(repo: &Repo) -> Result<String, Error> {
    let index_root = TempDir::new().map_err(|source| Error::Io { source })?;
    let index_file = index_root.path().join("index");
    repo.git_with_index(&index_file, &SNAPSHOT_READ_TREE)?;
    repo.git_with_index(&index_file, &SNAPSHOT_ADD_ALL)?;
    repo.git_with_index(&index_file, &SNAPSHOT_WRITE_TREE)
}

#[cfg(test)]
/// Capture tests: what real Git does with each recorded candidate
/// vector, grouped by the vector or runner under test.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by recorded vector in the order the module documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {
    use super::run;
    use crate::scenario::{Linear, modify_tracked, stage_index_only};

    /// Splits NUL-separated probe output into its non-empty records.
    fn records(raw: &str) -> Vec<&str> {
        raw.split('\u{0}')
            .filter(|record| !record.is_empty())
            .collect()
    }

    mod tracked_probe {
        use super::super::TRACKED_PROBE;
        use super::{Linear, modify_tracked, records, run, stage_index_only};
        use crate::scenario::add_untracked;

        #[test]
        fn reports_nothing_for_a_clean_checkout() {
            let linear = Linear::build().expect("the scenario must build");
            let raw = run(&linear.repo, &TRACKED_PROBE).expect("the probe must run");
            assert_eq!(records(&raw), Vec::<&str>::new());
        }

        #[test]
        fn reports_a_tracked_working_tree_modification() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let raw = run(&linear.repo, &TRACKED_PROBE).expect("the probe must run");
            assert_eq!(records(&raw), ["alpha.txt"]);
        }

        #[test]
        fn ignores_an_index_only_change_with_head_bytes_in_the_working_tree() {
            let linear = Linear::build().expect("the scenario must build");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            let raw = run(&linear.repo, &TRACKED_PROBE).expect("the probe must run");
            assert_eq!(records(&raw), Vec::<&str>::new());
        }

        #[test]
        fn ignores_an_untracked_addition() {
            let linear = Linear::build().expect("the scenario must build");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let raw = run(&linear.repo, &TRACKED_PROBE).expect("the probe must run");
            assert_eq!(records(&raw), Vec::<&str>::new());
        }
    }

    mod untracked_probe {
        use super::super::UNTRACKED_PROBE;
        use super::{Linear, records, run, stage_index_only};
        use crate::scenario::{add_ignored, add_untracked};

        #[test]
        fn reports_a_non_ignored_untracked_path() {
            let linear = Linear::build().expect("the scenario must build");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let raw = run(&linear.repo, &UNTRACKED_PROBE).expect("the probe must run");
            assert_eq!(records(&raw), ["untracked.txt"]);
        }

        #[test]
        fn excludes_an_ignored_path() {
            let linear = Linear::build().expect("the scenario must build");
            add_ignored(&linear.repo).expect("the mutation must apply");
            let raw = run(&linear.repo, &UNTRACKED_PROBE).expect("the probe must run");
            assert_eq!(records(&raw), Vec::<&str>::new());
        }

        #[test]
        fn ignores_an_index_only_change() {
            let linear = Linear::build().expect("the scenario must build");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            let raw = run(&linear.repo, &UNTRACKED_PROBE).expect("the probe must run");
            assert_eq!(records(&raw), Vec::<&str>::new());
        }
    }

    mod index_probe {
        use super::super::INDEX_PROBE;
        use super::{Linear, records, run, stage_index_only};

        #[test]
        fn reports_the_index_only_change_the_dispatch_probes_ignore() {
            let linear = Linear::build().expect("the scenario must build");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            let raw = run(&linear.repo, &INDEX_PROBE).expect("the probe must run");
            assert_eq!(records(&raw), ["alpha.txt"]);
        }
    }

    mod empty_tree_probe {
        use super::super::{EMPTY_TREE_ID, EMPTY_TREE_PROBE};
        use super::{Linear, run};

        #[test]
        fn reproduces_the_pinned_empty_tree_id() {
            let linear = Linear::build().expect("the scenario must build");
            let raw = run(&linear.repo, &EMPTY_TREE_PROBE).expect("the probe must run");
            assert_eq!(raw, EMPTY_TREE_ID);
        }
    }

    mod peel_to_commit {
        use super::super::{peel_to_commit, probe};
        use super::{Linear, run};
        use crate::scenario::Rooted;

        #[test]
        fn records_the_exact_vector() {
            assert_eq!(
                peel_to_commit("HEAD"),
                [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    "HEAD^{commit}",
                ]
            );
        }

        #[test]
        fn resolves_a_branch_alias_to_the_head_commit() {
            let linear = Linear::build().expect("the scenario must build");
            let raw = run(&linear.repo, &peel_to_commit("main")).expect("the alias must resolve");
            assert_eq!(raw, linear.second);
        }

        #[test]
        fn peels_an_annotated_tag_to_its_commit() {
            let linear = Linear::build().expect("the scenario must build");
            linear
                .repo
                .git(&["tag", "--annotate", "--message", "note", "v1"])
                .expect("the tag must be created");
            let raw = run(&linear.repo, &peel_to_commit("v1")).expect("the tag must peel");
            assert_eq!(raw, linear.second);
        }

        #[test]
        fn refuses_a_blob_expression() {
            let linear = Linear::build().expect("the scenario must build");
            let resolved =
                probe(&linear.repo, &peel_to_commit("HEAD:alpha.txt")).expect("the probe must run");
            assert_eq!(resolved, None);
        }

        #[test]
        fn refuses_a_missing_expression() {
            let linear = Linear::build().expect("the scenario must build");
            let resolved = probe(&linear.repo, &peel_to_commit("no-such-revision"))
                .expect("the probe must run");
            assert_eq!(resolved, None);
        }

        #[test]
        fn refuses_the_explicit_first_parent_of_a_root_commit() {
            let rooted = Rooted::build().expect("the scenario must build");
            let resolved =
                probe(&rooted.repo, &peel_to_commit("HEAD^1")).expect("the probe must run");
            assert_eq!(resolved, None);
        }
    }

    mod tree_of {
        use super::super::tree_of;
        use super::{Linear, run};

        #[test]
        fn records_the_exact_vector() {
            assert_eq!(
                tree_of("HEAD"),
                [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    "HEAD^{tree}",
                ]
            );
        }

        #[test]
        fn resolves_equal_trees_for_the_commit_and_its_tree_expression() {
            let linear = Linear::build().expect("the scenario must build");
            let by_alias = run(&linear.repo, &tree_of("HEAD")).expect("the alias must resolve");
            let by_id = run(&linear.repo, &tree_of(&linear.second)).expect("the ID must resolve");
            assert_eq!(by_alias, by_id);
        }
    }

    mod is_ancestor {
        use super::super::{is_ancestor, probe};
        use super::Linear;
        use crate::scenario::Forked;

        #[test]
        fn records_the_exact_vector() {
            assert_eq!(
                is_ancestor("a", "b"),
                ["merge-base", "--is-ancestor", "a", "b"]
            );
        }

        #[test]
        fn accepts_a_strict_ancestor() {
            let linear = Linear::build().expect("the scenario must build");
            let verdict = probe(&linear.repo, &is_ancestor(&linear.first, &linear.second))
                .expect("the probe must run");
            assert_eq!(verdict, Some(String::new()));
        }

        #[test]
        fn accepts_equal_commits_so_strictness_needs_a_separate_check() {
            let linear = Linear::build().expect("the scenario must build");
            let verdict = probe(&linear.repo, &is_ancestor(&linear.second, &linear.second))
                .expect("the probe must run");
            assert_eq!(verdict, Some(String::new()));
        }

        #[test]
        fn refuses_an_unmerged_side_branch() {
            let forked = Forked::build().expect("the scenario must build");
            let verdict = probe(&forked.repo, &is_ancestor(&forked.side, &forked.second))
                .expect("the probe must run");
            assert_eq!(verdict, None);
        }
    }

    mod name_status_diff {
        use super::super::{EMPTY_TREE_ID, name_status_diff, tree_of};
        use super::{Linear, records, run};
        use crate::scenario::{Merged, Rooted};

        #[test]
        fn records_the_exact_vector() {
            assert_eq!(
                name_status_diff("a", "b"),
                [
                    "diff-tree",
                    "-r",
                    "-z",
                    "--find-renames",
                    "--name-status",
                    "a",
                    "b",
                ]
            );
        }

        #[test]
        fn reports_modify_delete_add_and_pure_rename_statuses() {
            let linear = Linear::build().expect("the scenario must build");
            let raw = run(
                &linear.repo,
                &name_status_diff(&linear.first, &linear.second),
            )
            .expect("the diff must run");
            assert_eq!(
                records(&raw),
                [
                    "M",
                    "alpha.txt",
                    "D",
                    "beta.txt",
                    "A",
                    "delta.txt",
                    "R100",
                    "gamma.txt",
                    "moved/gamma.txt",
                ]
            );
        }

        #[test]
        fn reports_only_the_merged_branch_against_the_first_parent() {
            let merged = Merged::build().expect("the scenario must build");
            let raw = run(&merged.repo, &name_status_diff(&merged.ours, &merged.merge))
                .expect("the diff must run");
            assert_eq!(records(&raw), ["A", "feature.txt"]);
        }

        #[test]
        fn reports_every_root_path_as_added_from_the_empty_tree() {
            let rooted = Rooted::build().expect("the scenario must build");
            let root_tree = run(&rooted.repo, &tree_of("HEAD")).expect("the tree must resolve");
            let raw = run(&rooted.repo, &name_status_diff(EMPTY_TREE_ID, &root_tree))
                .expect("the diff must run");
            assert_eq!(records(&raw), ["A", "alpha.txt"]);
        }
    }

    mod patch_diff {
        use super::super::patch_diff;
        use super::{Linear, run};

        #[test]
        fn records_the_exact_vector() {
            assert_eq!(
                patch_diff("a", "b"),
                [
                    "diff-tree",
                    "-r",
                    "--find-renames",
                    "--unified=0",
                    "--patch",
                    "a",
                    "b",
                ]
            );
        }

        #[test]
        fn emits_zero_context_hunk_headers_for_every_content_change() {
            let linear = Linear::build().expect("the scenario must build");
            let raw = run(&linear.repo, &patch_diff(&linear.first, &linear.second))
                .expect("the diff must run");
            for header in ["@@ -2 +2 @@", "@@ -1 +0,0 @@", "@@ -0,0 +1 @@"] {
                assert!(raw.contains(header), "expected {header} in:\n{raw}");
            }
            assert!(
                raw.contains("rename from gamma.txt") && raw.contains("rename to moved/gamma.txt"),
                "expected pure-rename metadata in:\n{raw}"
            );
        }
    }

    mod probe {
        use super::super::probe;
        use super::Linear;

        #[test]
        fn distinguishes_resolution_from_refusal_without_failing() {
            let linear = Linear::build().expect("the scenario must build");
            let resolved = probe(&linear.repo, &["rev-parse", "HEAD"]).expect("the probe must run");
            assert_eq!(resolved, Some(linear.second.clone()));
            let refused = probe(
                &linear.repo,
                &["rev-parse", "--verify", "--quiet", "no-such"],
            )
            .expect("the probe must run");
            assert_eq!(refused, None);
        }
    }

    mod run {
        use super::super::run;
        use super::Linear;

        #[test]
        fn reports_a_failing_vector_with_its_arguments() {
            let linear = Linear::build().expect("the scenario must build");
            let error = run(&linear.repo, &["rev-parse", "--verify", "no-such"])
                .expect_err("the vector must fail");
            assert!(
                error.to_string().contains("rev-parse"),
                "the detail must name the arguments: {error}"
            );
        }
    }

    mod snapshot_tree {
        use super::super::{run, snapshot_tree, tree_of};
        use super::{Linear, modify_tracked, stage_index_only};
        use crate::scenario::{add_ignored, add_untracked};

        #[test]
        fn reproduces_the_identical_tree_for_identical_checkout_bytes() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let first = snapshot_tree(&linear.repo).expect("the first capture must run");
            let second = snapshot_tree(&linear.repo).expect("the second capture must run");
            assert_eq!(first, second);
        }

        #[test]
        fn equals_the_head_tree_for_a_clean_checkout() {
            let linear = Linear::build().expect("the scenario must build");
            let snapshot = snapshot_tree(&linear.repo).expect("the capture must run");
            let head_tree = run(&linear.repo, &tree_of("HEAD")).expect("the tree must resolve");
            assert_eq!(snapshot, head_tree);
        }

        #[test]
        fn includes_an_untracked_addition() {
            let linear = Linear::build().expect("the scenario must build");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let snapshot = snapshot_tree(&linear.repo).expect("the capture must run");
            let listing = linear
                .repo
                .git(&["ls-tree", "-r", "--name-only", &snapshot])
                .expect("the tree must list");
            assert!(
                listing.lines().any(|path| path == "untracked.txt"),
                "the snapshot must contain the untracked path: {listing}"
            );
        }

        #[test]
        fn excludes_an_ignored_path() {
            let linear = Linear::build().expect("the scenario must build");
            add_ignored(&linear.repo).expect("the mutation must apply");
            let snapshot = snapshot_tree(&linear.repo).expect("the capture must run");
            let listing = linear
                .repo
                .git(&["ls-tree", "-r", "--name-only", &snapshot])
                .expect("the tree must list");
            assert!(
                listing.lines().all(|path| path != "ignored.txt"),
                "the snapshot must exclude the ignored path: {listing}"
            );
        }

        #[test]
        fn excludes_index_only_staged_content() {
            let linear = Linear::build().expect("the scenario must build");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            let snapshot = snapshot_tree(&linear.repo).expect("the capture must run");
            let head_tree = run(&linear.repo, &tree_of("HEAD")).expect("the tree must resolve");
            assert_eq!(
                snapshot, head_tree,
                "working-tree bytes match HEAD, so the capture must too"
            );
        }

        #[test]
        fn leaves_the_real_index_and_status_untouched() {
            let linear = Linear::build().expect("the scenario must build");
            add_untracked(&linear.repo).expect("the mutation must apply");
            snapshot_tree(&linear.repo).expect("the capture must run");
            let status = linear
                .repo
                .git(&["status", "--porcelain=v1"])
                .expect("the status must run");
            assert_eq!(status, "?? untracked.txt");
        }

        #[test]
        fn changes_when_the_checkout_changes() {
            let linear = Linear::build().expect("the scenario must build");
            let before = snapshot_tree(&linear.repo).expect("the first capture must run");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let after = snapshot_tree(&linear.repo).expect("the second capture must run");
            assert_ne!(before, after);
        }
    }
}
