//! Selector dispatch and range validation (ARCHITECTURE
//! Section 6.2).
//!
//! The `HEAD` shorthand asks exactly one question first: do tracked
//! working-tree bytes differ from the `HEAD` tree, or does a
//! non-ignored untracked path exist? That pair is the whole
//! cleanliness probe, so the index never participates: an index-only
//! change dispatches clean and never becomes executed source. A dirty
//! checkout compares the `HEAD` tree against the captured checkout; a
//! clean one compares the first parent's tree against the `HEAD` tree,
//! and a root `HEAD` compares Git's empty tree against it. The root
//! case needs no special casing, because peeling `HEAD^1` simply does
//! not resolve.
//!
//! The exact canonical empty-tree object ID is the one explicit-range
//! start that is not a commit; it reuses the root rule's empty source
//! snapshot. Every commit range validates in the order ARCHITECTURE
//! Section 6.2 fixes, because `merge-base --is-ancestor` treats a
//! commit as its own ancestor: object-ID equality refuses the
//! identity-empty range first, and only then does the ancestry probe
//! decide the non-ancestor refusal. The probe's exit statuses are
//! distinguished rather than collapsed: exit one means not an
//! ancestor, and any greater exit is an operational failure, never a
//! refusal.
//!
//! The validated selector of [`crate::model::selector::Selector`]
//! already normalizes an omitted end to `HEAD` and refuses every other
//! end spelling, so this module never resolves an end expression: the
//! range's end is the recorded `HEAD` by construction.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible resolution is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the resolution lifecycle from probes to dispatch"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each resolution phase is one named single-call helper so the mechanics stay reviewable"
)]

use crate::failure::FailureClass;
use crate::git::command::{self, Completion, GitProjectionCause, Runner, output, probe};
use crate::git::snapshot::{self, RecordedInputs, object_id, peel_to_commit, tree_of};
use crate::model::repository::ObjectId;
use crate::model::selector::{
    AfterSnapshot, CommitTree, Dispatch, Selector, SelectorKind, SourceSnapshot,
};
use core::error;
use core::fmt;
use core::num::NonZeroI32;

/// The object ID of Git's well-known empty tree, the before snapshot
/// of a root `HEAD` (ARCHITECTURE Section 6.2).
pub const EMPTY_TREE_ID: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The tracked-dirtiness probe: paths whose working-tree bytes differ
/// from the `HEAD` tree. An index-only change whose working-tree bytes
/// still match `HEAD` produces no output.
pub const TRACKED_PROBE: [&str; 4] = ["diff", "--name-only", "-z", "HEAD"];

/// The untracked probe: non-ignored untracked paths, one per record.
pub const UNTRACKED_PROBE: [&str; 4] = ["ls-files", "--others", "--exclude-standard", "-z"];

/// The first-parent expression a clean `HEAD` peels; it does not
/// resolve at a root commit, which is exactly the root rule's
/// condition.
pub const FIRST_PARENT: &str = "HEAD^1";

/// The exit code `merge-base --is-ancestor` uses to report that the
/// first commit is not an ancestor of the second. Any greater code is
/// an operational failure.
pub const NOT_ANCESTOR_CODE: i32 = 1;

/// One failure while dispatching a selector.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the dispatch refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A Git call failed.
    Git {
        /// The underlying runner failure.
        source: command::Error,
    },
    /// A recorded value could not be read or parsed.
    Snapshot {
        /// The underlying preflight failure.
        source: snapshot::Error,
    },
    /// A revision expression does not resolve to a commit.
    Unresolvable {
        /// The refused expression.
        expression: String,
    },
    /// A range starts at the current `HEAD`, so it selects nothing.
    EmptyRange {
        /// The refused start expression.
        start: String,
        /// The commit both expressions name.
        head: ObjectId,
    },
    /// A valid commit that is not an ancestor of `HEAD` starts the
    /// range.
    NonAncestor {
        /// The refused start expression.
        start: String,
        /// The commit the start expression names.
        resolved: ObjectId,
    },
    /// The ancestry probe neither confirmed nor denied ancestry, which
    /// is an operational failure rather than a refusal.
    AncestryProbe {
        /// The commit the start expression names.
        start: ObjectId,
        /// The recorded `HEAD` commit.
        head: ObjectId,
        /// The rendered completion.
        completion: String,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    ///
    /// A refused selector meaning is the selector class; a Git call
    /// that produced no usable answer, including an ancestry probe
    /// that failed operationally, is the tooling class.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Git { source } => source.class(),
            Self::Snapshot { source } => source.class(),
            Self::Unresolvable { .. } | Self::EmptyRange { .. } | Self::NonAncestor { .. } => {
                FailureClass::Selector
            }
            Self::AncestryProbe { .. } => FailureClass::Tooling,
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Git { source } => write!(f, "{source}"),
            Self::Snapshot { source } => write!(f, "{source}"),
            Self::Unresolvable { expression } => {
                write!(f, "expression {expression} does not resolve to a commit")
            }
            Self::EmptyRange { start, head } => write!(
                f,
                "range start {start} resolves to the current HEAD {head}: \
                 an identity-empty range selects nothing"
            ),
            Self::NonAncestor { start, resolved } => write!(
                f,
                "range start {start} resolves to {resolved}, which is not an ancestor of HEAD"
            ),
            Self::AncestryProbe {
                start,
                head,
                completion,
            } => write!(
                f,
                "the ancestry probe for {start} against {head} {completion}"
            ),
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
            Self::Git { source } => Some(source),
            Self::Snapshot { source } => Some(source),
            Self::Unresolvable { .. }
            | Self::EmptyRange { .. }
            | Self::NonAncestor { .. }
            | Self::AncestryProbe { .. } => None,
        }
    }
}

impl From<command::Error> for Error {
    #[inline]
    fn from(source: command::Error) -> Self {
        Self::Git { source }
    }
}

impl From<snapshot::Error> for Error {
    #[inline]
    fn from(source: snapshot::Error) -> Self {
        Self::Snapshot { source }
    }
}

/// The ancestry probe for two resolved commits. Exit zero means
/// ancestor-or-equal, so strictness needs the separate inequality
/// check this module performs first.
#[inline]
#[must_use]
pub fn is_ancestor(start: ObjectId, head: ObjectId) -> [String; 4] {
    [
        "merge-base".to_owned(),
        "--is-ancestor".to_owned(),
        start.to_string(),
        head.to_string(),
    ]
}

/// Chooses the dispatch rule one validated selector takes, with the
/// snapshots that rule compares.
///
/// # Errors
///
/// Returns a refusal for an unresolvable, identity-empty, or
/// non-ancestor range start, and a tooling failure when a Git call
/// produces no usable answer.
#[inline]
pub fn dispatch(
    runner: &dyn Runner,
    selector: &Selector,
    inputs: RecordedInputs,
) -> Result<Dispatch, Error> {
    let result = (|| {
        let head = commit_tree(runner, inputs.head())?;
        match selector.kind() {
            SelectorKind::CurrentChange => current_change(runner, head, inputs),
            SelectorKind::BaseToHead { start } => range(runner, head, start.text()),
        }
    })();
    observed(runner, result)
}

/// Retains one selector-resolution projection refusal against the exact most
/// recent completed Git child while preserving the typed resolution error.
fn observed<Value>(runner: &dyn Runner, result: Result<Value, Error>) -> Result<Value, Error> {
    if let Err(source) = &result {
        runner.observe_completed(GitProjectionCause::Resolve {
            class: source.class(),
            detail: source.to_string(),
        });
    }
    result
}

/// Applies the pending-checkout, first-parent, or root rule.
fn current_change(
    runner: &dyn Runner,
    head: CommitTree,
    inputs: RecordedInputs,
) -> Result<Dispatch, Error> {
    if pending(runner)? {
        return Ok(Dispatch::PendingCheckout {
            head,
            checkout: inputs.checkout(),
        });
    }
    match probe(runner, &peel_to_commit(FIRST_PARENT))? {
        None => Ok(Dispatch::Root { head }),
        Some(text) => {
            let parent = commit_tree(runner, object_id(&text, "first parent")?)?;
            Ok(Dispatch::FirstParent { parent, head })
        }
    }
}

/// Whether the checkout carries pending changes: tracked bytes that
/// differ from the `HEAD` tree, or a non-ignored untracked path. The
/// index is deliberately absent from this question.
fn pending(runner: &dyn Runner) -> Result<bool, Error> {
    let tracked = output(runner, &TRACKED_PROBE)?;
    let untracked = output(runner, &UNTRACKED_PROBE)?;
    Ok(!tracked.is_empty() || !untracked.is_empty())
}

/// Validates one explicit range and resolves it to the endpoint tree
/// pair from its start to `HEAD`.
fn range(runner: &dyn Runner, head: CommitTree, start: &str) -> Result<Dispatch, Error> {
    if start == EMPTY_TREE_ID {
        return Ok(Dispatch::EmptyTreeRange { head });
    }
    let Some(text) = probe(runner, &peel_to_commit(start))? else {
        return Err(Error::Unresolvable {
            expression: start.to_owned(),
        });
    };
    let resolved = object_id(&text, "range start")?;
    if resolved == head.commit {
        return Err(Error::EmptyRange {
            start: start.to_owned(),
            head: head.commit,
        });
    }
    require_ancestor(runner, start, resolved, head.commit)?;
    Ok(Dispatch::Range {
        start: commit_tree(runner, resolved)?,
        head,
    })
}

/// Refuses a start that is not an ancestor of `HEAD`, distinguishing
/// the probe's refusal from its operational failures.
fn require_ancestor(
    runner: &dyn Runner,
    start: &str,
    resolved: ObjectId,
    head: ObjectId,
) -> Result<(), Error> {
    let vector = is_ancestor(resolved, head);
    let arguments: Vec<&str> = vector.iter().map(String::as_str).collect();
    let completion = runner.run(&arguments)?;
    match completion {
        Completion::Succeeded { .. } => Ok(()),
        Completion::Refused { code, .. } if code == not_ancestor() => Err(Error::NonAncestor {
            start: start.to_owned(),
            resolved,
        }),
        Completion::Refused { .. } | Completion::Signalled => Err(Error::AncestryProbe {
            start: resolved,
            head,
            completion: completion.to_string(),
        }),
    }
}

/// The exit code that reports a non-ancestor, as a non-zero value.
fn not_ancestor() -> NonZeroI32 {
    NonZeroI32::new(NOT_ANCESTOR_CODE).unwrap_or(NonZeroI32::MIN)
}

/// Resolves one commit and the tree it points at.
fn commit_tree(runner: &dyn Runner, commit: ObjectId) -> Result<CommitTree, Error> {
    let text = output(runner, &tree_of(&commit.to_string()))?;
    Ok(CommitTree {
        commit,
        tree: object_id(&text, "commit tree")?,
    })
}

/// The object ID of one snapshot's tree, which for the empty-tree
/// snapshot is Git's well-known constant.
///
#[inline]
#[must_use]
pub const fn snapshot_tree(snapshot: SourceSnapshot) -> ObjectId {
    match snapshot {
        SourceSnapshot::EmptyTree => ObjectId::from_bytes([
            0x4b, 0x82, 0x5d, 0xc6, 0x42, 0xcb, 0x6e, 0xb9, 0xa0, 0x60, 0xe5, 0x4b, 0xf8, 0xd6,
            0x92, 0x88, 0xfb, 0xee, 0x49, 0x04,
        ]),
        SourceSnapshot::Commit(commit) => commit.tree,
        SourceSnapshot::Checkout { tree } => tree,
    }
}

/// The object ID of one after-side snapshot's tree.
#[inline]
#[must_use]
pub const fn after_tree(snapshot: AfterSnapshot) -> ObjectId {
    match snapshot {
        AfterSnapshot::Commit(commit) => commit.tree,
        AfterSnapshot::Checkout { tree } => tree,
    }
}

#[cfg(test)]
/// Dispatch tests: every ratified selector rule and refusal against
/// real repositories, including parity with the ratified Stage 0.3
/// reference resolver, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
#[expect(
    clippy::panic,
    reason = "let-else destructuring in tests refuses with a panic by design"
)]
#[expect(
    clippy::std_instead_of_alloc,
    reason = "the test-only scripted runner uses the standard library collection directly"
)]
mod tests {
    use super::{after_tree, snapshot_tree};
    use crate::git::command::{Completion, Error as CommandError, ProcessRunner, Runner};
    use crate::git::snapshot::{RecordedInputs, read};
    use crate::model::selector::{Dispatch, Selector};
    use core::cell::RefCell;
    use core::num::NonZeroI32;
    use fixture_harness::scratch::Repo;
    use std::collections::VecDeque;
    use std::path::Path;

    /// A runner that returns prepared answers in call order.
    #[derive(Debug)]
    struct QueueRunner(RefCell<VecDeque<Result<Completion, CommandError>>>);

    impl QueueRunner {
        /// Builds one answer queue.
        fn new(answers: Vec<Result<Completion, CommandError>>) -> Self {
            Self(RefCell::new(answers.into()))
        }

        /// Removes the next prepared answer.
        fn next(&self) -> Result<Completion, CommandError> {
            self.0
                .borrow_mut()
                .pop_front()
                .expect("the fixture must prepare every call")
        }
    }

    #[expect(
        clippy::missing_trait_methods,
        reason = "the fixture intentionally retains the cancellable defaults"
    )]
    impl Runner for QueueRunner {
        fn run(&self, _arguments: &[&str]) -> Result<Completion, CommandError> {
            self.next()
        }

        fn run_with_index(
            &self,
            _index_file: &Path,
            _arguments: &[&str],
        ) -> Result<Completion, CommandError> {
            self.next()
        }
    }

    /// One successful command answer.
    fn success(stdout: &str) -> Completion {
        Completion::Succeeded {
            stdout: stdout.to_owned(),
        }
    }

    /// One refused command answer.
    fn refused(code: i32) -> Completion {
        Completion::Refused {
            code: NonZeroI32::new(code).expect("the fixture exit code must be non-zero"),
            stderr: "operational failure".to_owned(),
        }
    }

    /// One runner error.
    fn runner_error() -> CommandError {
        CommandError::Encoding {
            arguments: vec!["scripted".to_owned()],
        }
    }

    /// A runner rooted at one scenario repository.
    fn runner(repo: &Repo) -> ProcessRunner {
        ProcessRunner::new(repo.path().to_path_buf())
    }

    /// The recorded inputs of one scenario repository.
    fn inputs(repo: &Repo) -> RecordedInputs {
        read(&runner(repo)).expect("the inputs must record")
    }

    /// One validated selector.
    fn selector(text: &str) -> Selector {
        Selector::parse(text).expect("the selector must parse")
    }

    /// The rendered before and after tree IDs of one dispatch.
    fn trees(dispatch: Dispatch) -> (String, String) {
        let before = snapshot_tree(dispatch.before_snapshot());
        let after = after_tree(dispatch.after_snapshot());
        (before.to_string(), after.to_string())
    }

    /// The selector-resolution error contracts.
    mod error_contract {
        use super::super::Error;
        use crate::failure::FailureClass;
        use crate::git::{command, snapshot};
        use crate::model::repository::ObjectId;
        use core::error::Error as _;
        use core::iter::repeat_n;

        /// One valid object ID.
        fn object_id(byte: char) -> ObjectId {
            ObjectId::parse(&repeat_n(byte, 40).collect::<String>())
                .expect("the fixture object ID must parse")
        }

        #[test]
        fn wrapped_adapter_errors_retain_their_sources_and_classes() {
            let git = Error::from(command::Error::Encoding {
                arguments: vec!["show".to_owned()],
            });
            let snapshot = Error::from(snapshot::Error::Unresolvable { expression: "HEAD" });
            assert_eq!(git.class(), FailureClass::Tooling);
            assert_eq!(snapshot.class(), FailureClass::Repository);
            assert!(git.source().is_some());
            assert!(snapshot.source().is_some());
            assert!(git.to_string().contains("outside UTF-8"));
            assert!(snapshot.to_string().contains("does not resolve"));
        }

        #[test]
        fn selector_refusals_have_no_source() {
            let start = object_id('a');
            let head = object_id('b');
            let errors = [
                Error::Unresolvable {
                    expression: "missing".to_owned(),
                },
                Error::EmptyRange {
                    start: "HEAD".to_owned(),
                    head,
                },
                Error::NonAncestor {
                    start: "topic".to_owned(),
                    resolved: start,
                },
                Error::AncestryProbe {
                    start,
                    head,
                    completion: "was terminated by a signal".to_owned(),
                },
            ];
            for error in errors {
                assert!(matches!(
                    error.class(),
                    FailureClass::Selector | FailureClass::Tooling
                ));
                assert!(error.source().is_none());
                assert!(!error.to_string().is_empty());
            }
        }
    }

    /// Scripted adapter failures that real repository scenarios cannot
    /// portably produce.
    mod adapter_failures {
        use super::super::{Error, dispatch, snapshot_tree};
        use super::{QueueRunner, refused, runner_error, selector, success};
        use crate::failure::FailureClass;
        use crate::model::repository::ObjectId;
        use crate::model::selector::{CommitTree, SourceSnapshot};
        use fixture_harness::scenario::Linear;

        /// A successful `HEAD` tree lookup.
        fn head_tree(linear: &Linear) -> super::Completion {
            success(&linear.second)
        }

        /// The successful prefix of a clean current-change dispatch.
        fn clean_head(linear: &Linear) -> Vec<Result<super::Completion, super::CommandError>> {
            vec![Ok(head_tree(linear)), Ok(success("")), Ok(success(""))]
        }

        /// The successful prefix of a range dispatch through its start.
        fn range_start(linear: &Linear) -> Vec<Result<super::Completion, super::CommandError>> {
            vec![Ok(head_tree(linear)), Ok(success(&linear.first))]
        }

        /// Dispatches one prepared answer sequence and returns its refusal.
        fn error(
            linear: &Linear,
            text: &str,
            answers: Vec<Result<super::Completion, super::CommandError>>,
        ) -> Error {
            dispatch(
                &QueueRunner::new(answers),
                &selector(text),
                super::inputs(&linear.repo),
            )
            .expect_err("the scripted adapter failure must propagate")
        }

        #[test]
        fn retains_runner_errors_from_every_resolution_phase() {
            let linear = Linear::build().expect("the scenario must build");
            let range = format!("{}..", linear.first);
            let mut tracked = vec![Ok(head_tree(&linear))];
            tracked.push(Err(runner_error()));
            let mut untracked = vec![Ok(head_tree(&linear)), Ok(success(""))];
            untracked.push(Err(runner_error()));
            let mut parent_probe = clean_head(&linear);
            parent_probe.push(Err(runner_error()));
            let mut parent_tree = clean_head(&linear);
            parent_tree.push(Ok(success(&linear.first)));
            parent_tree.push(Err(runner_error()));
            let mut range_probe = vec![Ok(head_tree(&linear))];
            range_probe.push(Err(runner_error()));
            let mut ancestry = range_start(&linear);
            ancestry.push(Err(runner_error()));
            let mut range_tree = range_start(&linear);
            range_tree.push(Ok(success("")));
            range_tree.push(Err(runner_error()));
            for (text, answers) in [
                ("HEAD", vec![Err(runner_error())]),
                ("HEAD", tracked),
                ("HEAD", untracked),
                ("HEAD", parent_probe),
                ("HEAD", parent_tree),
                (&range, range_probe),
                (&range, ancestry),
                (&range, range_tree),
            ] {
                assert!(matches!(error(&linear, text, answers), Error::Git { .. }));
            }
        }

        #[test]
        fn refuses_malformed_object_ids_from_every_resolution_phase() {
            let linear = Linear::build().expect("the scenario must build");
            let range = format!("{}..", linear.first);
            let mut parent = clean_head(&linear);
            parent.push(Ok(success("malformed")));
            let mut parent_tree = clean_head(&linear);
            parent_tree.push(Ok(success(&linear.first)));
            parent_tree.push(Ok(success("malformed")));
            let range_start = vec![Ok(head_tree(&linear)), Ok(success("malformed"))];
            let mut range_tree = super::adapter_failures::range_start(&linear);
            range_tree.push(Ok(success("")));
            range_tree.push(Ok(success("malformed")));
            for (text, answers) in [
                ("HEAD", parent),
                ("HEAD", parent_tree),
                (&range, range_start),
                (&range, range_tree),
            ] {
                assert!(matches!(
                    error(&linear, text, answers),
                    Error::Snapshot { .. }
                ));
            }
        }

        #[test]
        fn classifies_operational_ancestry_completions_as_tooling_failures() {
            let linear = Linear::build().expect("the scenario must build");
            let range = format!("{}..", linear.first);
            for completion in [refused(2), super::Completion::Signalled] {
                let mut answers = range_start(&linear);
                answers.push(Ok(completion));
                let failure = error(&linear, &range, answers);
                assert!(matches!(failure, Error::AncestryProbe { .. }));
                assert_eq!(failure.class(), FailureClass::Tooling);
            }
        }

        #[test]
        fn returns_each_snapshot_provenance_tree() {
            let commit = ObjectId::parse(&"a".repeat(40)).expect("the commit must parse");
            let tree = ObjectId::parse(&"b".repeat(40)).expect("the tree must parse");
            let commit_tree = CommitTree { commit, tree };
            assert_eq!(
                snapshot_tree(SourceSnapshot::EmptyTree).to_string(),
                super::super::EMPTY_TREE_ID
            );
            assert_eq!(snapshot_tree(SourceSnapshot::Commit(commit_tree)), tree);
            assert_eq!(snapshot_tree(SourceSnapshot::Checkout { tree }), tree);
        }
    }

    mod dispatch {
        use super::super::dispatch;
        use super::{QueueRunner, Repo, inputs, refused, runner, selector, success, trees};
        use crate::git::command::Error as CommandError;
        use crate::model::selector::{Dispatch, SourceSnapshot};
        use fixture_harness::scenario::{
            Forked, Linear, Merged, Rooted, add_ignored, add_untracked, modify_tracked,
            stage_index_only,
        };

        /// The dispatch one selector takes in one repository.
        fn resolved(repo: &Repo, text: &str) -> Dispatch {
            dispatch(&runner(repo), &selector(text), inputs(repo))
                .expect("the selector must dispatch")
        }

        #[test]
        fn takes_the_first_parent_rule_for_a_clean_head() {
            let linear = Linear::build().expect("the scenario must build");
            let dispatch = resolved(&linear.repo, "HEAD");
            assert_eq!(dispatch.dispatch_name(), "first-parent");
            assert_eq!(dispatch.head().commit.to_string(), linear.second);
        }

        #[test]
        fn takes_the_pending_checkout_rule_for_a_tracked_modification() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let dispatch = resolved(&linear.repo, "HEAD");
            assert_eq!(dispatch.dispatch_name(), "pending-checkout");
        }

        #[test]
        fn takes_the_pending_checkout_rule_for_an_untracked_addition() {
            let linear = Linear::build().expect("the scenario must build");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let dispatch = resolved(&linear.repo, "HEAD");
            assert_eq!(dispatch.dispatch_name(), "pending-checkout");
        }

        #[test]
        fn dispatches_an_index_only_change_as_clean() {
            let linear = Linear::build().expect("the scenario must build");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            let dispatch = resolved(&linear.repo, "HEAD");
            assert_eq!(dispatch.dispatch_name(), "first-parent");
        }

        #[test]
        fn dispatches_an_ignored_addition_as_clean() {
            let linear = Linear::build().expect("the scenario must build");
            add_ignored(&linear.repo).expect("the mutation must apply");
            let dispatch = resolved(&linear.repo, "HEAD");
            assert_eq!(dispatch.dispatch_name(), "first-parent");
        }

        #[test]
        fn takes_the_merge_commits_first_parent() {
            let merged = Merged::build().expect("the scenario must build");
            let dispatch = resolved(&merged.repo, "HEAD");
            let Dispatch::FirstParent { parent, .. } = dispatch else {
                panic!("a clean merge HEAD must take the first-parent rule: {dispatch:?}");
            };
            assert_eq!(parent.commit.to_string(), merged.ours);
        }

        #[test]
        fn takes_the_root_rule_for_a_parentless_head() {
            let rooted = Rooted::build().expect("the scenario must build");
            let dispatch = resolved(&rooted.repo, "HEAD");
            assert_eq!(dispatch.dispatch_name(), "root");
            assert_eq!(trees(dispatch).0, super::super::EMPTY_TREE_ID);
        }

        #[test]
        fn resolves_an_explicit_range_to_its_endpoint_trees() {
            let linear = Linear::build().expect("the scenario must build");
            let dispatch = resolved(&linear.repo, &format!("{}..HEAD", linear.first));
            let Dispatch::Range { start, head } = dispatch else {
                panic!("an explicit range must take the range rule: {dispatch:?}");
            };
            assert_eq!(start.commit.to_string(), linear.first);
            assert_eq!(head.commit.to_string(), linear.second);
        }

        #[test]
        fn resolves_the_canonical_empty_tree_as_a_range_start() {
            let linear = Linear::build().expect("the scenario must build");
            let dispatch = dispatch(
                &runner(&linear.repo),
                &selector(&format!("{}..HEAD", super::super::EMPTY_TREE_ID)),
                inputs(&linear.repo),
            )
            .expect("the empty-tree range must dispatch");
            assert_eq!(dispatch.dispatch_name(), "range");
            assert_eq!(dispatch.before_snapshot(), SourceSnapshot::EmptyTree);
            assert_eq!(trees(dispatch).0, super::super::EMPTY_TREE_ID);
        }

        #[test]
        fn normalizes_an_omitted_end_to_head() {
            let linear = Linear::build().expect("the scenario must build");
            let omitted = resolved(&linear.repo, &format!("{}..", linear.first));
            let supplied = resolved(&linear.repo, &format!("{}..HEAD", linear.first));
            assert_eq!(omitted, supplied);
        }

        #[test]
        fn ignores_pending_changes_in_an_explicit_range() {
            let linear = Linear::build().expect("the scenario must build");
            let clean = resolved(&linear.repo, &format!("{}..", linear.first));
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let dirty = resolved(&linear.repo, &format!("{}..", linear.first));
            assert_eq!(clean, dirty);
        }

        #[test]
        fn refuses_an_identity_empty_range() {
            let linear = Linear::build().expect("the scenario must build");
            let error = dispatch(
                &runner(&linear.repo),
                &selector(&format!("{}..", linear.second)),
                inputs(&linear.repo),
            )
            .expect_err("a range starting at HEAD must refuse");
            assert!(
                error.to_string().contains("identity-empty"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_non_ancestor_start() {
            let forked = Forked::build().expect("the scenario must build");
            let error = dispatch(
                &runner(&forked.repo),
                &selector(&format!("{}..", forked.side)),
                inputs(&forked.repo),
            )
            .expect_err("an unmerged side tip must refuse");
            assert!(
                error.to_string().contains("not an ancestor"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_unresolvable_start() {
            let linear = Linear::build().expect("the scenario must build");
            let error = dispatch(
                &runner(&linear.repo),
                &selector("refs/heads/absent.."),
                inputs(&linear.repo),
            )
            .expect_err("an unresolvable start must refuse");
            assert!(
                error.to_string().contains("does not resolve"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_nonexistent_parent_expression_with_no_special_casing() {
            let rooted = Rooted::build().expect("the scenario must build");
            let error = dispatch(
                &runner(&rooted.repo),
                &selector("HEAD^1.."),
                inputs(&rooted.repo),
            )
            .expect_err("a nonexistent parent must refuse");
            assert!(
                error.to_string().contains("does not resolve"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_tree_expression_that_is_not_a_commit() {
            /// The expression naming the `HEAD` tree object itself.
            const TREE_EXPRESSION: &str = concat!("HEAD^{", "tree}");

            let linear = Linear::build().expect("the scenario must build");
            let tree = linear
                .repo
                .git(&["rev-parse", TREE_EXPRESSION])
                .expect("the tree must resolve");
            let error = dispatch(
                &runner(&linear.repo),
                &selector(&format!("{tree}..")),
                inputs(&linear.repo),
            )
            .expect_err("a tree start must refuse");
            assert!(
                error.to_string().contains("does not resolve"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn retains_each_scripted_range_projection_refusal() {
            let linear = Linear::build().expect("the scenario must build");
            let range = format!("{}..", linear.first);
            let cases = [
                (
                    range.clone(),
                    vec![Ok(success(&linear.second)), Ok(refused(1))],
                    "does not resolve",
                ),
                (
                    range.clone(),
                    vec![
                        Ok(success(&linear.second)),
                        Err(CommandError::Spawn {
                            arguments: vec!["rev-parse".to_owned()],
                            detail: "scripted range probe refusal".to_owned(),
                        }),
                    ],
                    "scripted range probe refusal",
                ),
                (
                    range.clone(),
                    vec![Ok(success(&linear.second)), Ok(success("malformed"))],
                    "object ID",
                ),
                (
                    range,
                    vec![
                        Ok(success(&linear.second)),
                        Ok(success(&linear.first)),
                        Ok(success("")),
                        Ok(success("malformed")),
                    ],
                    "object ID",
                ),
            ];
            for (text, answers, expected) in cases {
                let error = dispatch(
                    &QueueRunner::new(answers),
                    &selector(&text),
                    inputs(&linear.repo),
                )
                .expect_err("the scripted range projection must refuse");
                assert!(
                    error.to_string().contains(expected),
                    "unexpected rendering: {error}"
                );
            }
        }
    }

    mod parity {
        use super::super::dispatch;
        use super::{Repo, inputs, runner, selector, trees};
        use fixture_harness::scenario::{
            Linear, Merged, Rewritten, Rooted, add_untracked, modify_tracked, stage_index_only,
        };
        use fixture_harness::selector as reference;

        /// Asserts that the production dispatch and the ratified
        /// reference resolver agree on the rule, the recorded `HEAD`,
        /// and both snapshot trees.
        fn agree(repo: &Repo, text: &str) {
            let parsed = reference::Selector::parse(text).expect("the reference must parse");
            let expected = reference::resolve(repo, &parsed).expect("the reference must resolve");
            let recorded = inputs(repo);
            let actual = dispatch(&runner(repo), &selector(text), recorded)
                .expect("the production adapter must dispatch");
            let (before, after) = trees(actual);
            assert_eq!(
                (
                    actual.dispatch_name(),
                    recorded.head().to_string(),
                    before,
                    after,
                    recorded.checkout().to_string()
                ),
                (
                    reference_name(expected.dispatch),
                    expected.head,
                    expected.before_tree,
                    expected.after_tree,
                    expected.checkout
                ),
                "dispatch parity failed for selector {text}"
            );
        }

        /// The stable name of one reference dispatch outcome.
        const fn reference_name(dispatch: reference::Dispatch) -> &'static str {
            match dispatch {
                reference::Dispatch::PendingCheckout => "pending-checkout",
                reference::Dispatch::FirstParent => "first-parent",
                reference::Dispatch::Root => "root",
                reference::Dispatch::Range => "range",
            }
        }

        #[test]
        fn matches_the_reference_on_a_clean_head() {
            let linear = Linear::build().expect("the scenario must build");
            agree(&linear.repo, "HEAD");
        }

        #[test]
        fn matches_the_reference_on_a_dirty_head() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            add_untracked(&linear.repo).expect("the mutation must apply");
            agree(&linear.repo, "HEAD");
        }

        #[test]
        fn matches_the_reference_on_an_index_only_change() {
            let linear = Linear::build().expect("the scenario must build");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            agree(&linear.repo, "HEAD");
        }

        #[test]
        fn matches_the_reference_on_a_merge_head() {
            let merged = Merged::build().expect("the scenario must build");
            agree(&merged.repo, "HEAD");
        }

        #[test]
        fn matches_the_reference_on_a_root_head() {
            let rooted = Rooted::build().expect("the scenario must build");
            agree(&rooted.repo, "HEAD");
        }

        #[test]
        fn matches_the_reference_on_a_rename_head() {
            let rewritten = Rewritten::build().expect("the scenario must build");
            agree(&rewritten.repo, "HEAD");
        }

        #[test]
        fn matches_the_reference_on_an_explicit_range() {
            let linear = Linear::build().expect("the scenario must build");
            agree(&linear.repo, &format!("{}..HEAD", linear.first));
        }

        #[test]
        fn matches_the_reference_on_a_range_with_an_omitted_end() {
            let linear = Linear::build().expect("the scenario must build");
            agree(&linear.repo, &format!("{}..", linear.first));
        }
    }
}

#[cfg(test)]
/// Generated selector-dispatch contracts that exercise the public boundary.
#[expect(
    clippy::expect_used,
    reason = "property tests fail by panicking; the harness reports the message"
)]
mod proptests {
    /// The `dispatch` contract for the canonical empty-tree range.
    mod dispatch {
        use super::super::{EMPTY_TREE_ID, Error, dispatch, snapshot_tree};
        use crate::git::command::{Completion, Error as CommandError, ProcessRunner, Runner};
        use crate::git::snapshot::read;
        use crate::model::selector::{Dispatch, Selector};
        use alloc::collections::VecDeque;
        use core::cell::RefCell;
        use core::num::NonZeroI32;
        use fixture_harness::scenario::{Linear, modify_tracked};
        use proptest::prelude::{ProptestConfig, any, prop_assert, prop_assert_eq, proptest};
        use proptest::string::string_regex;
        use std::path::Path;

        /// A runner that returns prepared answers in call order.
        #[derive(Debug)]
        struct QueueRunner(RefCell<VecDeque<Result<Completion, CommandError>>>);

        impl QueueRunner {
            /// Builds one answer queue.
            fn new(answers: Vec<Result<Completion, CommandError>>) -> Self {
                Self(RefCell::new(answers.into()))
            }

            /// Removes the next prepared answer.
            fn next(&self) -> Result<Completion, CommandError> {
                self.0
                    .borrow_mut()
                    .pop_front()
                    .expect("the generated fixture must prepare every call")
            }
        }

        #[expect(
            clippy::missing_trait_methods,
            reason = "the generated fixture intentionally retains the cancellable defaults"
        )]
        impl Runner for QueueRunner {
            fn run(&self, _arguments: &[&str]) -> Result<Completion, CommandError> {
                self.next()
            }

            fn run_with_index(
                &self,
                _index_file: &Path,
                _arguments: &[&str],
            ) -> Result<Completion, CommandError> {
                self.next()
            }
        }

        /// One successful command answer.
        fn success(stdout: &str) -> Completion {
            Completion::Succeeded {
                stdout: stdout.to_owned(),
            }
        }

        /// One ordinary command refusal.
        fn refused(code: i32) -> Completion {
            Completion::Refused {
                code: NonZeroI32::new(code).expect("the refusal code must be non-zero"),
                stderr: "generated refusal".to_owned(),
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn the_empty_tree_range_is_independent_of_end_spelling_and_checkout_state(
                explicit_end in any::<bool>(),
                dirty_checkout in any::<bool>(),
            ) {
                let linear = Linear::build().expect("the scenario must build");
                if dirty_checkout {
                    modify_tracked(&linear.repo).expect("the checkout mutation must apply");
                }
                let runner = ProcessRunner::new(linear.repo.path().to_path_buf());
                let inputs = read(&runner).expect("the invocation inputs must record");
                let text = if explicit_end {
                    format!("{EMPTY_TREE_ID}..HEAD")
                } else {
                    format!("{EMPTY_TREE_ID}..")
                };
                let selector = Selector::parse(&text).expect("the generated selector must parse");

                let resolved = dispatch(&runner, &selector, inputs)
                    .expect("the canonical empty-tree range must dispatch");

                let is_empty_tree_range = matches!(resolved, Dispatch::EmptyTreeRange { .. });
                prop_assert!(is_empty_tree_range);
                prop_assert_eq!(resolved.head().commit.to_string(), linear.second);
                prop_assert_eq!(
                    snapshot_tree(resolved.before_snapshot()).to_string(),
                    EMPTY_TREE_ID
                );
            }

            #[test]
            fn every_ordinary_range_projection_preserves_its_exact_outcome(
                invalid_object in string_regex("[g-z]{1,16}")
                    .expect("the pattern must compile"),
            ) {
                let linear = Linear::build().expect("the scenario must build");
                let process = ProcessRunner::new(linear.repo.path().to_path_buf());
                let inputs = read(&process).expect("the invocation inputs must record");
                let range = Selector::parse(&format!("{}..", linear.first))
                    .expect("the strict range must parse");
                let head_tree = || Ok(success(&linear.second));

                let strict = dispatch(
                    &QueueRunner::new(vec![
                        head_tree(),
                        Ok(success(&linear.first)),
                        Ok(success("")),
                        Ok(success(&linear.first)),
                    ]),
                    &range,
                    inputs,
                )
                .expect("a strict generated ancestor must dispatch");
                let is_range = matches!(strict, Dispatch::Range { .. });
                prop_assert!(is_range);

                let unresolvable = dispatch(
                    &QueueRunner::new(vec![head_tree(), Ok(refused(1))]),
                    &range,
                    inputs,
                )
                .expect_err("a refused start probe must remain unresolvable");
                let is_unresolvable = matches!(unresolvable, Error::Unresolvable { .. });
                prop_assert!(is_unresolvable);

                let operational = dispatch(
                    &QueueRunner::new(vec![
                        head_tree(),
                        Err(CommandError::Spawn {
                            arguments: vec!["rev-parse".to_owned()],
                            detail: "generated range probe refusal".to_owned(),
                        }),
                    ]),
                    &range,
                    inputs,
                )
                .expect_err("a failed start probe must remain operational");
                let is_git = matches!(operational, Error::Git { .. });
                prop_assert!(is_git);

                let malformed_start = dispatch(
                    &QueueRunner::new(vec![head_tree(), Ok(success(&invalid_object))]),
                    &range,
                    inputs,
                )
                .expect_err("a malformed start object must refuse");
                let is_snapshot = matches!(malformed_start, Error::Snapshot { .. });
                prop_assert!(is_snapshot);

                let identity = Selector::parse("HEAD..").expect("the identity range must parse");
                let empty = dispatch(
                    &QueueRunner::new(vec![
                        head_tree(),
                        Ok(success(&inputs.head().to_string())),
                    ]),
                    &identity,
                    inputs,
                )
                .expect_err("an identity-empty range must refuse");
                let is_empty = matches!(empty, Error::EmptyRange { .. });
                prop_assert!(is_empty);

                let non_ancestor = dispatch(
                    &QueueRunner::new(vec![
                        head_tree(),
                        Ok(success(&linear.first)),
                        Ok(refused(1)),
                    ]),
                    &range,
                    inputs,
                )
                .expect_err("a refused ancestry probe must reject the start");
                let is_non_ancestor = matches!(non_ancestor, Error::NonAncestor { .. });
                prop_assert!(is_non_ancestor);

                let malformed_tree = dispatch(
                    &QueueRunner::new(vec![
                        head_tree(),
                        Ok(success(&linear.first)),
                        Ok(success("")),
                        Ok(success(&invalid_object)),
                    ]),
                    &range,
                    inputs,
                )
                .expect_err("a malformed range tree must refuse");
                let is_tree_snapshot = matches!(malformed_tree, Error::Snapshot { .. });
                prop_assert!(is_tree_snapshot);
            }
        }
    }
}
