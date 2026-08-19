//! Repository, `HEAD`, and checkout-snapshot capture (ARCHITECTURE
//! Section 6.1).
//!
//! Preflight records exactly the executed bytes: the `HEAD` commit and
//! a tree object built from the current working tree under an
//! invocation-owned index file. The capture is `read-tree HEAD`, then
//! `add --all`, then `write-tree`, using the repository's object store
//! but never its real index, so identical checkout bytes reproduce an
//! identical tree object ID, non-ignored untracked paths are included,
//! ignored paths are excluded, and index-only staged content never
//! enters the snapshot. Those two object IDs are the recorded inputs
//! postflight rechecks (IDEA Section 5.1).
//!
//! Every value Git returns is parsed into the validated model types
//! before it leaves this module, so no later stage handles a raw
//! object ID or path string.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible capture is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the preflight lifecycle from vectors to recorded inputs"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::cargo::configuration;
use crate::failure::FailureClass;
use crate::git::command::{self, GitProjectionCause, Runner, output, probe};
use crate::model::repository::{
    AbsolutePath, BuildConfiguration, CargoExecutionInputs, ObjectId, RepositorySnapshot,
    Subdirectory, ToolVersions,
};
use core::error;
use core::fmt;
use std::collections::BTreeSet;
use std::io;
use tempfile::TempDir;

/// The repository-root vector: the canonical working-tree root.
pub const TOPLEVEL: [&str; 2] = ["rev-parse", "--show-toplevel"];

/// The first snapshot step: seed the invocation-owned index from the
/// `HEAD` tree so tracked-but-ignored paths survive the capture.
pub const SNAPSHOT_READ_TREE: [&str; 2] = ["read-tree", "HEAD"];

/// The second snapshot step: stage every tracked modification and
/// deletion and every non-ignored untracked addition into the
/// invocation-owned index, from working-tree bytes only.
pub const SNAPSHOT_ADD_ALL: [&str; 2] = ["add", "--all"];

/// The third snapshot step: write the invocation-owned index as a tree
/// object whose ID is the stable capture of the current checkout.
pub const SNAPSHOT_WRITE_TREE: [&str; 1] = ["write-tree"];

/// The file name the invocation-owned index takes inside its own
/// temporary directory.
pub const INDEX_FILE_NAME: &str = "index";

/// One failure while recording the repository state.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the preflight refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Cargo configuration inputs could not be captured.
    Configuration {
        /// The exact configuration refusal.
        source: configuration::Error,
    },
    /// A Git call failed.
    Git {
        /// The underlying runner failure.
        source: command::Error,
    },
    /// A revision expression did not resolve, which for `HEAD` means
    /// the repository has no commit to record.
    Unresolvable {
        /// The refused expression.
        expression: &'static str,
    },
    /// Git returned a value outside the validated model grammar.
    Identity {
        /// The domain the value belongs to.
        domain: &'static str,
        /// The rendered parse failure.
        detail: String,
    },
    /// The invocation-owned index directory could not be created.
    IndexRoot {
        /// The rendered filesystem failure.
        detail: String,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    ///
    /// Preflight either could not talk to Git, which is a tooling
    /// failure, or found no usable repository state, which is the
    /// repository class of ARCHITECTURE Section 11.2.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Configuration { source } => source.class(),
            Self::Git { source } => source.class(),
            Self::Unresolvable { .. } | Self::Identity { .. } | Self::IndexRoot { .. } => {
                FailureClass::Repository
            }
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration { source } => write!(f, "{source}"),
            Self::Git { source } => write!(f, "{source}"),
            Self::Unresolvable { expression } => {
                write!(f, "{expression} does not resolve to a commit")
            }
            Self::Identity { domain, detail } => {
                write!(f, "git returned an unusable {domain}: {detail}")
            }
            Self::IndexRoot { detail } => write!(
                f,
                "the invocation-owned index directory could not be created: {detail}"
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
            Self::Configuration { source } => Some(source),
            Self::Git { source } => Some(source),
            Self::Unresolvable { .. } | Self::Identity { .. } | Self::IndexRoot { .. } => None,
        }
    }
}

impl From<command::Error> for Error {
    #[inline]
    fn from(source: command::Error) -> Self {
        Self::Git { source }
    }
}

/// The recorded invocation inputs of IDEA Section 5.1: the executed
/// bytes, named by object ID.
///
/// The pair is recorded for every dispatch, including an explicit
/// range, because it is what postflight must find unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordedInputs {
    /// The initial `HEAD` commit.
    head: ObjectId,
    /// The captured current-checkout tree.
    checkout: ObjectId,
}

impl RecordedInputs {
    /// The initial `HEAD` commit.
    #[inline]
    #[must_use]
    pub const fn head(self) -> ObjectId {
        self.head
    }

    /// The captured current-checkout tree.
    #[inline]
    #[must_use]
    pub const fn checkout(self) -> ObjectId {
        self.checkout
    }

    /// Composes the recorded repository state of ARCHITECTURE
    /// Section 4.1 from these inputs and the remaining preflight
    /// components.
    ///
    /// # Errors
    ///
    /// Returns an error when an invocation-owned output root lies
    /// inside the repository.
    #[inline]
    pub fn into_snapshot(
        self,
        root: AbsolutePath,
        workspace_root: Subdirectory,
        build_configuration: BuildConfiguration,
        cargo_execution_inputs: CargoExecutionInputs,
        excluded_roots: BTreeSet<AbsolutePath>,
        tool_versions: ToolVersions,
    ) -> Result<RepositorySnapshot, Error> {
        RepositorySnapshot::new(
            root,
            self.head,
            self.checkout,
            workspace_root,
            build_configuration,
            cargo_execution_inputs,
            excluded_roots,
            tool_versions,
        )
        .map_err(|source| Error::Identity {
            domain: "repository snapshot",
            detail: source.to_string(),
        })
    }
}

/// Reads the canonical repository root.
///
/// # Errors
///
/// Returns an error when Git cannot run or reports a root outside the
/// validated absolute-path grammar.
#[inline]
pub fn root(runner: &dyn Runner) -> Result<AbsolutePath, Error> {
    let result = output(runner, &TOPLEVEL)
        .map_err(Error::from)
        .and_then(|text| {
            AbsolutePath::parse(&text).map_err(|source| Error::Identity {
                domain: "repository root",
                detail: source.to_string(),
            })
        });
    observed(runner, result)
}

/// Records the invocation inputs: the initial `HEAD` commit and the
/// captured current-checkout tree.
///
/// # Errors
///
/// Returns an error when Git cannot run, `HEAD` names no commit, the
/// invocation-owned index cannot be created, or Git returns an object
/// ID outside the validated grammar.
#[inline]
pub fn read(runner: &dyn Runner) -> Result<RecordedInputs, Error> {
    Ok(RecordedInputs {
        head: head(runner)?,
        checkout: checkout(runner)?,
    })
}

/// Resolves the initial `HEAD` commit.
///
/// # Errors
///
/// Returns an error when Git cannot run, `HEAD` names no commit, or
/// the resolved ID lies outside the validated grammar.
#[inline]
pub fn head(runner: &dyn Runner) -> Result<ObjectId, Error> {
    let result = probe(runner, &peel_to_commit("HEAD"))
        .map_err(Error::from)
        .and_then(|answer| {
            let text = answer.ok_or(Error::Unresolvable { expression: "HEAD" })?;
            object_id(&text, "HEAD commit")
        });
    observed(runner, result)
}

/// Captures the current checkout as a tree object under an
/// invocation-owned index file.
///
/// # Errors
///
/// Returns an error when the index directory cannot be created, a
/// snapshot step fails, or Git returns an object ID outside the
/// validated grammar.
#[inline]
pub fn checkout(runner: &dyn Runner) -> Result<ObjectId, Error> {
    let result = checkout_with(runner, TempDir::new);
    observed(runner, result)
}

/// Captures a checkout with an injectable index-root creator.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the creator seam makes index-root failure observable without changing process-global state"
    )
)]
fn checkout_with(
    runner: &dyn Runner,
    create: fn() -> io::Result<TempDir>,
) -> Result<ObjectId, Error> {
    runner.discard_completed();
    let index_root = create().map_err(|source| Error::IndexRoot {
        detail: source.to_string(),
    })?;
    let index_file = index_root.path().join(INDEX_FILE_NAME);
    for step in [SNAPSHOT_READ_TREE.as_slice(), SNAPSHOT_ADD_ALL.as_slice()] {
        let completion = runner.run_with_index(&index_file, step)?;
        match completion {
            command::Completion::Succeeded { .. } => {}
            command::Completion::Refused { .. } | command::Completion::Signalled => {
                let source = command::Error::Failed {
                    arguments: step.iter().map(|part| (*part).to_owned()).collect(),
                    completion: completion.to_string(),
                };
                runner.observe_completed(GitProjectionCause::Command {
                    source: Box::new(source.clone()),
                });
                return Err(Error::Git { source });
            }
        }
    }
    let completion = runner.run_with_index(&index_file, SNAPSHOT_WRITE_TREE.as_slice())?;
    match completion {
        command::Completion::Succeeded { stdout } => {
            object_id(stdout.trim_end_matches(['\n', '\r']), "checkout tree")
        }
        command::Completion::Refused { .. } | command::Completion::Signalled => Err(Error::Git {
            source: observed_command_failure(
                runner,
                command::Error::Failed {
                    arguments: SNAPSHOT_WRITE_TREE
                        .iter()
                        .map(|part| (*part).to_owned())
                        .collect(),
                    completion: completion.to_string(),
                },
            ),
        }),
    }
}

/// Retains one command-owned refusal against the exact completed Git child.
#[expect(
    clippy::single_call_fn,
    reason = "the named adapter keeps the final indexed snapshot refusal source-authored"
)]
fn observed_command_failure(runner: &dyn Runner, source: command::Error) -> command::Error {
    runner.observe_completed(GitProjectionCause::Command {
        source: Box::new(source.clone()),
    });
    source
}

/// Retains one snapshot projection refusal against the exact completed Git
/// child without changing its ordinary typed return path.
fn observed<Value>(runner: &dyn Runner, result: Result<Value, Error>) -> Result<Value, Error> {
    if let Err(source) = &result {
        runner.observe_completed(GitProjectionCause::Snapshot {
            class: source.class(),
            detail: source.to_string(),
        });
    }
    result
}

/// The resolve-and-peel vector for one revision expression: verify it
/// resolves, peel it to a commit, and print the object ID.
///
/// `--end-of-options` keeps an expression from being read as an
/// option, and `--quiet` turns resolution failure into a bare non-zero
/// exit rather than a diagnostic.
#[inline]
#[must_use]
pub fn peel_to_commit(expression: &str) -> [String; 5] {
    peeled(expression, "commit")
}

/// The tree-resolution vector for one revision expression.
#[inline]
#[must_use]
pub fn tree_of(expression: &str) -> [String; 5] {
    peeled(expression, "tree")
}

/// The shared `rev-parse --verify` peeling vector.
fn peeled(expression: &str, object: &str) -> [String; 5] {
    [
        "rev-parse".to_owned(),
        "--verify".to_owned(),
        "--quiet".to_owned(),
        "--end-of-options".to_owned(),
        format!("{expression}^{{{object}}}"),
    ]
}

/// Parses one object ID Git returned.
///
/// # Errors
///
/// Returns an error when the text is not exactly forty lowercase
/// hexadecimal digits.
#[inline]
pub fn object_id(text: &str, domain: &'static str) -> Result<ObjectId, Error> {
    ObjectId::parse(text).map_err(|source| Error::Identity {
        domain,
        detail: source.to_string(),
    })
}

#[cfg(test)]
/// Preflight tests: the recorded inputs each checkout state produces,
/// their parity with the ratified Stage 0.3 capture, and the
/// composition into a repository snapshot, grouped by contract
/// function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
mod tests {
    use crate::git::command::{Completion, Error as CommandError, ProcessRunner, Runner};
    use core::cell::RefCell;
    use core::num::NonZeroI32;
    use fixture_harness::scenario::Linear;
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
    fn refused() -> Completion {
        let one: i32 = 1;
        Completion::Refused {
            code: NonZeroI32::new(one).expect("one is non-zero"),
            stderr: "missing".to_owned(),
        }
    }

    /// The snapshot error rendering and source contracts.
    mod error_contract {
        use super::super::Error;
        use crate::git::command::Error as CommandError;
        use core::error::Error as _;

        #[test]
        fn a_command_error_retains_and_renders_its_source() {
            let error = Error::from(CommandError::Encoding {
                arguments: vec!["show".to_owned()],
            });
            assert_eq!(error.to_string(), "git show produced output outside UTF-8");
            assert!(error.source().is_some());
        }

        #[test]
        fn repository_refusals_render_without_sources() {
            for (error, expected) in [
                (
                    Error::Unresolvable { expression: "HEAD" },
                    "HEAD does not resolve to a commit".to_owned(),
                ),
                (
                    Error::Identity {
                        domain: "HEAD commit",
                        detail: "bad object ID".to_owned(),
                    },
                    "git returned an unusable HEAD commit: bad object ID".to_owned(),
                ),
                (
                    Error::IndexRoot {
                        detail: "read-only".to_owned(),
                    },
                    "the invocation-owned index directory could not be created: read-only"
                        .to_owned(),
                ),
            ] {
                assert_eq!(error.to_string(), expected);
                assert!(error.source().is_none());
            }
        }
    }

    /// A runner rooted at one scenario repository.
    fn runner(repo: &Repo) -> ProcessRunner {
        ProcessRunner::new(repo.path().to_path_buf())
    }

    /// The tree object of one revision, as the fixture reports it.
    fn tree(repo: &Repo, expression: &str) -> String {
        repo.git(&["rev-parse", "--verify", &format!("{expression}^{{tree}}")])
            .expect("the tree must resolve")
    }

    mod root {
        use super::super::root;
        use super::{CommandError, Linear, QueueRunner, runner, success};
        use std::fs;

        #[test]
        fn reports_the_canonical_repository_root() {
            let linear = Linear::build().expect("the scenario must build");
            let reported = root(&runner(&linear.repo)).expect("the root must resolve");
            let expected =
                fs::canonicalize(linear.repo.path()).expect("the root must canonicalize");
            assert_eq!(
                reported.to_string(),
                expected.to_string_lossy(),
                "the reported root must be the canonical working-tree root"
            );
        }

        #[test]
        fn refuses_a_non_absolute_reported_root() {
            let error = root(&QueueRunner::new(vec![Ok(success("relative/repo"))]))
                .expect_err("a relative root must refuse");
            assert!(matches!(error, super::super::Error::Identity { .. }));
        }

        #[test]
        fn retains_a_runner_error() {
            let expected = CommandError::Encoding {
                arguments: vec!["root".to_owned()],
            };
            assert_eq!(
                root(&QueueRunner::new(vec![Err(expected.clone())])),
                Err(super::super::Error::Git { source: expected })
            );
        }
    }

    mod head {
        use super::super::head;
        use super::{Linear, QueueRunner, refused, runner};
        use fixture_harness::scenario::stage_index_only;

        #[test]
        fn records_the_current_head_commit() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = head(&runner(&linear.repo)).expect("HEAD must resolve");
            assert_eq!(recorded.to_string(), linear.second);
        }

        #[test]
        fn ignores_the_index_when_recording_head() {
            let linear = Linear::build().expect("the scenario must build");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            let recorded = head(&runner(&linear.repo)).expect("HEAD must resolve");
            assert_eq!(recorded.to_string(), linear.second);
        }

        #[test]
        fn refuses_an_unresolvable_head() {
            assert_eq!(
                head(&QueueRunner::new(vec![Ok(refused())])),
                Err(super::super::Error::Unresolvable { expression: "HEAD" })
            );
        }
    }

    mod checkout {
        use super::super::{checkout, checkout_with};
        use super::{Linear, QueueRunner, refused, runner, success, tree};
        use crate::git::command::{Completion, Error as CommandError};
        use fixture_harness::capture::snapshot_tree;
        use fixture_harness::scenario::{
            add_ignored, add_untracked, modify_tracked, stage_index_only,
        };
        use std::io;

        #[test]
        fn captures_the_head_tree_for_a_clean_checkout() {
            let linear = Linear::build().expect("the scenario must build");
            let captured = checkout(&runner(&linear.repo)).expect("the capture must run");
            assert_eq!(captured.to_string(), tree(&linear.repo, "HEAD"));
        }

        #[test]
        fn captures_a_tracked_modification() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let captured = checkout(&runner(&linear.repo)).expect("the capture must run");
            assert_ne!(captured.to_string(), tree(&linear.repo, "HEAD"));
        }

        #[test]
        fn captures_an_untracked_addition() {
            let linear = Linear::build().expect("the scenario must build");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let captured = checkout(&runner(&linear.repo)).expect("the capture must run");
            assert_ne!(captured.to_string(), tree(&linear.repo, "HEAD"));
        }

        #[test]
        fn excludes_an_ignored_addition() {
            let linear = Linear::build().expect("the scenario must build");
            add_ignored(&linear.repo).expect("the mutation must apply");
            let captured = checkout(&runner(&linear.repo)).expect("the capture must run");
            assert_eq!(captured.to_string(), tree(&linear.repo, "HEAD"));
        }

        #[test]
        fn excludes_an_index_only_change() {
            let linear = Linear::build().expect("the scenario must build");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            let captured = checkout(&runner(&linear.repo)).expect("the capture must run");
            assert_eq!(captured.to_string(), tree(&linear.repo, "HEAD"));
        }

        #[test]
        fn leaves_the_real_index_untouched() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            checkout(&runner(&linear.repo)).expect("the capture must run");
            assert_eq!(
                linear
                    .repo
                    .git(&["status", "--porcelain=v1"])
                    .expect("the status must run"),
                " M alpha.txt"
            );
        }

        #[test]
        fn matches_the_ratified_stage_zero_capture() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let captured = checkout(&runner(&linear.repo)).expect("the capture must run");
            let reference = snapshot_tree(&linear.repo).expect("the reference capture must run");
            assert_eq!(captured.to_string(), reference);
        }

        #[test]
        fn retains_a_snapshot_step_runner_error() {
            let expected = CommandError::Encoding {
                arguments: vec!["read-tree".to_owned()],
            };
            let error = checkout(&QueueRunner::new(vec![Err(expected.clone())]))
                .expect_err("a runner error must refuse the snapshot");
            assert_eq!(error, super::super::Error::Git { source: expected });
        }

        #[test]
        fn retains_an_index_root_creation_error() {
            let error = checkout_with(&QueueRunner::new(Vec::new()), || {
                Err(io::Error::other("index root unavailable"))
            })
            .expect_err("an unavailable index root must refuse the snapshot");
            assert!(matches!(error, super::super::Error::IndexRoot { .. }));
        }

        #[test]
        fn refuses_a_non_zero_snapshot_step() {
            let error = checkout(&QueueRunner::new(vec![Ok(refused())]))
                .expect_err("a refused step must refuse the snapshot");
            assert!(matches!(error, super::super::Error::Git { .. }));
        }

        #[test]
        fn refuses_a_signalled_snapshot_step() {
            let error = checkout(&QueueRunner::new(vec![Ok(Completion::Signalled)]))
                .expect_err("a signalled step must refuse the snapshot");
            assert!(matches!(error, super::super::Error::Git { .. }));
        }

        #[test]
        fn refuses_an_invalid_checkout_tree_id() {
            let error = checkout(&QueueRunner::new(vec![
                Ok(success("")),
                Ok(success("")),
                Ok(success("not-an-object-id")),
            ]))
            .expect_err("an invalid tree ID must refuse the snapshot");
            assert!(matches!(error, super::super::Error::Identity { .. }));
        }

        #[test]
        fn retains_a_write_tree_runner_error() {
            let expected = CommandError::Encoding {
                arguments: vec!["write-tree".to_owned()],
            };
            let error = checkout(&QueueRunner::new(vec![
                Ok(success("")),
                Ok(success("")),
                Err(expected.clone()),
            ]))
            .expect_err("a write-tree runner error must refuse the snapshot");
            assert_eq!(error, super::super::Error::Git { source: expected });
        }

        #[test]
        fn refuses_a_non_zero_write_tree() {
            let error = checkout(&QueueRunner::new(vec![
                Ok(success("")),
                Ok(success("")),
                Ok(refused()),
            ]))
            .expect_err("a refused write-tree must refuse the snapshot");
            assert!(matches!(error, super::super::Error::Git { .. }));
        }

        #[test]
        fn refuses_a_signalled_write_tree() {
            let error = checkout(&QueueRunner::new(vec![
                Ok(success("")),
                Ok(success("")),
                Ok(Completion::Signalled),
            ]))
            .expect_err("a signalled write-tree must refuse the snapshot");
            assert!(matches!(error, super::super::Error::Git { .. }));
        }
    }

    mod read {
        use super::super::read;
        use super::{CommandError, Linear, QueueRunner, runner, success, tree};

        #[test]
        fn records_both_invocation_inputs() {
            let linear = Linear::build().expect("the scenario must build");
            let inputs = read(&runner(&linear.repo)).expect("the inputs must record");
            assert_eq!(inputs.head().to_string(), linear.second);
            assert_eq!(inputs.checkout().to_string(), tree(&linear.repo, "HEAD"));
        }

        #[test]
        fn retains_a_head_runner_error() {
            let expected = CommandError::Encoding {
                arguments: vec!["head".to_owned()],
            };
            assert_eq!(
                read(&QueueRunner::new(vec![Err(expected.clone())])),
                Err(super::super::Error::Git { source: expected })
            );
        }

        #[test]
        fn retains_a_checkout_runner_error() {
            let expected = CommandError::Encoding {
                arguments: vec!["read-tree".to_owned()],
            };
            let head = "0123456789abcdef0123456789abcdef01234567";
            assert_eq!(
                read(&QueueRunner::new(vec![
                    Ok(success(head)),
                    Err(expected.clone())
                ])),
                Err(super::super::Error::Git { source: expected })
            );
        }
    }

    mod into_snapshot {
        use super::super::read;
        use super::{Linear, runner};
        use crate::model::repository::{
            AbsolutePath, BuildConfiguration, FeatureSelection, Profile, Subdirectory,
            TargetTriple, ToolName, ToolVersions, Version, fixture_cargo_execution_inputs,
        };
        use std::collections::BTreeSet;

        /// The effective build configuration every test composes with.
        fn configuration() -> BuildConfiguration {
            BuildConfiguration {
                target: TargetTriple::parse("x86_64-unknown-linux-gnu")
                    .expect("the triple must parse"),
                profile: Profile::Test,
                features: FeatureSelection::Default,
            }
        }

        /// The pinned compiler table every test composes with.
        fn versions() -> ToolVersions {
            ToolVersions::new(vec![(
                ToolName::Rustc,
                Version::parse("1.97.0").expect("the version must parse"),
            )])
            .expect("the table must build")
        }

        #[test]
        fn carries_the_recorded_inputs_into_the_model_snapshot() {
            let linear = Linear::build().expect("the scenario must build");
            let inputs = read(&runner(&linear.repo)).expect("the inputs must record");
            let root = AbsolutePath::parse("/workspace/repository").expect("the root must parse");
            let snapshot = inputs
                .into_snapshot(
                    root,
                    Subdirectory::Root,
                    configuration(),
                    fixture_cargo_execution_inputs(),
                    BTreeSet::new(),
                    versions(),
                )
                .expect("the snapshot must compose");
            assert_eq!(snapshot.head(), inputs.head());
            assert_eq!(snapshot.checkout(), inputs.checkout());
        }

        #[test]
        fn refuses_an_output_root_inside_the_repository() {
            let linear = Linear::build().expect("the scenario must build");
            let inputs = read(&runner(&linear.repo)).expect("the inputs must record");
            let root = AbsolutePath::parse("/workspace/repository").expect("the root must parse");
            let inside = AbsolutePath::parse("/workspace/repository/target")
                .expect("the output root must parse");
            let error = inputs
                .into_snapshot(
                    root,
                    Subdirectory::Root,
                    configuration(),
                    fixture_cargo_execution_inputs(),
                    BTreeSet::from([inside]),
                    versions(),
                )
                .expect_err("an output root inside the repository must refuse");
            assert!(
                error.to_string().contains("repository snapshot"),
                "unexpected rendering: {error}"
            );
        }
    }

    /// The revision-vector and object-ID parsing contracts.
    mod identity_helpers {
        use super::super::{object_id, tree_of};

        #[test]
        fn builds_a_tree_peeling_vector() {
            assert_eq!(
                tree_of("HEAD"),
                [
                    "rev-parse".to_owned(),
                    "--verify".to_owned(),
                    "--quiet".to_owned(),
                    "--end-of-options".to_owned(),
                    "HEAD^{tree}".to_owned(),
                ]
            );
        }

        #[test]
        fn refuses_an_invalid_object_id() {
            let error = object_id("not-an-object-id", "checkout tree")
                .expect_err("an invalid object ID must refuse");
            assert!(error.to_string().contains("unusable checkout tree"));
        }
    }

    mod class {
        use super::super::Error;
        use crate::failure::FailureClass;
        use crate::git::command::Error as CommandError;

        #[test]
        fn reports_a_missing_head_as_a_repository_failure() {
            let error = Error::Unresolvable { expression: "HEAD" };
            assert_eq!(error.class(), FailureClass::Repository);
        }

        #[test]
        fn reports_a_runner_failure_as_an_external_tool_failure() {
            let error = Error::Git {
                source: CommandError::Encoding {
                    arguments: vec!["rev-parse".to_owned()],
                },
            };
            assert_eq!(error.class(), FailureClass::Tooling);
        }
    }
}
