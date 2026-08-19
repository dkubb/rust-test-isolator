//! Postflight input-drift detection (IDEA Section 5.1; ARCHITECTURE
//! Section 6.1).
//!
//! Preflight recorded exactly two object IDs: the initial `HEAD`
//! commit and the captured checkout tree. Postflight recomputes both
//! the same way and compares. Any difference is a stale-input failure
//! in the repository class, because the evidence the invocation
//! carries describes bytes that are no longer on disk, so no verdict
//! resting on it can be trusted.
//!
//! The recorded pair is the executed bytes and nothing else, which
//! decides two cases exactly. A child command that rewrites a tracked
//! file, adds a non-ignored file, or commits is caught, because all
//! three change one of the two recorded IDs. An index-only staging
//! made during the invocation is not drift, because the working-tree
//! bytes Cargo and the tests read did not change and the capture reads
//! working-tree bytes only.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible rechecking is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the postflight lifecycle from drift evidence to verification"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]

use crate::cargo::configuration::{self, ConfigurationInputs, InheritedEnvironment};
use crate::failure::{FailureClass, InputStability};
use crate::git::command::Runner;
use crate::git::snapshot::{self, RecordedInputs, checkout, head};
use crate::model::repository::ObjectId;
use core::error;
use core::fmt;

/// The recorded input that changed, with both values as evidence.
#[expect(
    clippy::exhaustive_enums,
    reason = "the recorded inputs of IDEA Section 5.1 are exactly two: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Drift {
    /// `HEAD` moved during the invocation.
    Head {
        /// The commit preflight recorded.
        recorded: ObjectId,
        /// The commit postflight found.
        found: ObjectId,
    },
    /// The checkout bytes changed during the invocation.
    Checkout {
        /// The tree preflight recorded.
        recorded: ObjectId,
        /// The tree postflight found.
        found: ObjectId,
    },
}

impl Drift {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Head { .. } => "head",
            Self::Checkout { .. } => "checkout",
        }
    }
}

impl fmt::Display for Drift {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Head { recorded, found } => {
                write!(f, "HEAD moved from {recorded} to {found}")
            }
            Self::Checkout { recorded, found } => {
                write!(f, "the captured checkout moved from {recorded} to {found}")
            }
        }
    }
}

/// One failure while rechecking the recorded inputs.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the postflight refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Captured Cargo configuration could not be rechecked.
    Configuration {
        /// The exact configuration verification refusal.
        source: configuration::Error,
    },
    /// A recorded input could not be recomputed.
    Snapshot {
        /// The underlying preflight failure.
        source: snapshot::Error,
    },
    /// A recorded input changed during the invocation.
    Stale {
        /// The input that changed, with both values.
        drift: Drift,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Configuration { source } => source.class(),
            Self::Snapshot { source } => source.class(),
            Self::Stale { .. } => FailureClass::Repository,
        }
    }

    /// Whether the recorded inputs survived to postflight.
    ///
    /// A failure to recompute them is not itself drift: it reports
    /// that stability is unknown, which fails the same way for a
    /// different reason.
    #[inline]
    #[must_use]
    pub const fn stability(&self) -> InputStability {
        match self {
            Self::Configuration { .. } | Self::Snapshot { .. } | Self::Stale { .. } => {
                InputStability::Drifted
            }
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration { source } => write!(f, "{source}"),
            Self::Snapshot { source } => write!(f, "{source}"),
            Self::Stale { drift } => {
                write!(f, "a recorded input drifted during the invocation: {drift}")
            }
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
            Self::Snapshot { source } => Some(source),
            Self::Stale { .. } => None,
        }
    }
}

impl From<snapshot::Error> for Error {
    #[inline]
    fn from(source: snapshot::Error) -> Self {
        Self::Snapshot { source }
    }
}

impl From<configuration::Error> for Error {
    #[inline]
    fn from(source: configuration::Error) -> Self {
        Self::Configuration { source }
    }
}

/// Recomputes the recorded inputs and reports the first drift it
/// finds, or `None` when both survived.
///
/// `HEAD` is checked first, because a moved `HEAD` explains a moved
/// checkout and is the more useful diagnosis.
///
/// # Errors
///
/// Returns an error when a recorded input cannot be recomputed.
#[inline]
pub fn inspect(runner: &dyn Runner, inputs: RecordedInputs) -> Result<Option<Drift>, Error> {
    let found = head(runner)?;
    if found != inputs.head() {
        return Ok(Some(Drift::Head {
            recorded: inputs.head(),
            found,
        }));
    }
    let captured = checkout(runner)?;
    if captured != inputs.checkout() {
        return Ok(Some(Drift::Checkout {
            recorded: inputs.checkout(),
            found: captured,
        }));
    }
    Ok(None)
}

/// Proves that the recorded inputs survived the invocation.
///
/// # Errors
///
/// Returns [`Error::Stale`] when a recorded input changed, and a
/// preflight failure when one cannot be recomputed.
#[inline]
pub fn verify(runner: &dyn Runner, inputs: RecordedInputs) -> Result<InputStability, Error> {
    inspect(runner, inputs)?.map_or(Ok(InputStability::Stable), |drift| {
        Err(Error::Stale { drift })
    })
}

/// Verifies both Cargo configuration inputs and the recorded Git state.
///
/// # Errors
///
/// Returns a configuration refusal before consulting Git when any ignored or
/// external Cargo source changed, otherwise returns the ordinary Git
/// postflight result.
#[inline]
pub fn verify_with_configuration(
    runner: &dyn Runner,
    inputs: RecordedInputs,
    configuration: &ConfigurationInputs,
) -> Result<InputStability, Error> {
    configuration.verify()?;
    verify(runner, inputs)
}

/// Verifies the complete ignored, external, and ambient Cargo input capture
/// before consulting Git.
///
/// # Errors
///
/// Returns the first Cargo configuration or environment refusal, otherwise
/// returns the ordinary Git postflight result.
#[inline(never)]
pub fn verify_with_cargo_inputs(
    runner: &dyn Runner,
    inputs: RecordedInputs,
    configuration: &ConfigurationInputs,
    environment: &InheritedEnvironment,
) -> Result<InputStability, Error> {
    configuration.verify()?;
    environment.verify()?;
    verify(runner, inputs)
}

#[cfg(test)]
/// Postflight tests: the drift each mid-invocation mutation does and
/// does not produce, and the exit status a stale input carries,
/// grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
#[expect(
    clippy::std_instead_of_alloc,
    reason = "the test-only scripted runner uses the standard library collection directly"
)]
mod tests {
    use super::{inspect, verify, verify_with_cargo_inputs, verify_with_configuration};
    use crate::cargo::configuration::{
        ConfigurationInputs, InheritedEnvironment, fixture_drifted_environment,
    };
    use crate::failure::{FailureClass, InputStability};
    use crate::git::command::{Completion, Error as CommandError, ProcessRunner, Runner};
    use crate::git::snapshot::{RecordedInputs, read};
    use crate::process::REMOVED_VARIABLES;
    use core::cell::RefCell;
    use core::error::Error as _;
    use fixture_harness::scenario::Linear;
    use fixture_harness::scratch::Repo;
    use std::collections::VecDeque;
    use std::fs;
    use std::path::Path;
    use tempfile::tempdir;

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

    #[test]
    fn refuses_cargo_configuration_drift_before_git_recheck() {
        let scenario = Linear::build().expect("the repository scenario must build");
        let repo = &scenario.repo;
        let cargo_home = tempdir().expect("the Cargo home must build");
        let configuration = ConfigurationInputs::capture(repo.path(), cargo_home.path())
            .expect("the absent configuration candidates must capture");
        let config = repo.path().join(".cargo/config.toml");
        fs::create_dir_all(config.parent().expect("the config path must have a parent"))
            .expect("the config directory must build");
        fs::write(&config, "[build]\njobs = 1\n").expect("the ignored config must be written");

        let error = verify_with_configuration(&runner(repo), inputs(repo), &configuration)
            .expect_err("Cargo configuration drift must refuse postflight");

        assert!(matches!(error, super::Error::Configuration { .. }));
        assert_eq!(error.class(), FailureClass::Repository);
        assert_eq!(error.stability(), InputStability::Drifted);
        assert!(error.to_string().contains("Cargo configuration"));
        assert!(error.source().is_some());
    }

    #[test]
    fn accepts_stable_configuration_environment_and_git_inputs() {
        let scenario = Linear::build().expect("the repository scenario must build");
        let repo = &scenario.repo;
        let cargo_home = tempdir().expect("the Cargo home must build");
        let configuration = ConfigurationInputs::capture(repo.path(), cargo_home.path())
            .expect("the absent configuration candidates must capture");
        let environment = InheritedEnvironment::capture(&REMOVED_VARIABLES)
            .expect("the inherited environment must capture");
        let recorded = inputs(repo);

        assert_eq!(
            verify_with_configuration(&runner(repo), recorded, &configuration),
            Ok(InputStability::Stable),
        );
        assert_eq!(
            verify_with_cargo_inputs(&runner(repo), recorded, &configuration, &environment,),
            Ok(InputStability::Stable),
        );
    }

    #[test]
    fn refuses_configuration_and_environment_drift_in_order() {
        let scenario = Linear::build().expect("the repository scenario must build");
        let repo = &scenario.repo;
        let cargo_home = tempdir().expect("the Cargo home must build");
        let configuration = ConfigurationInputs::capture(repo.path(), cargo_home.path())
            .expect("the absent configuration candidates must capture");
        let environment = InheritedEnvironment::capture(&REMOVED_VARIABLES)
            .expect("the inherited environment must capture");
        let config = repo.path().join(".cargo/config.toml");
        fs::create_dir_all(config.parent().expect("the config path must have a parent"))
            .expect("the config directory must build");
        fs::write(&config, "[build]\njobs = 1\n").expect("the ignored config must be written");

        let configuration_error =
            verify_with_cargo_inputs(&runner(repo), inputs(repo), &configuration, &environment)
                .expect_err("configuration drift must refuse first");

        assert!(matches!(
            configuration_error,
            super::Error::Configuration { .. }
        ));
        let stable_configuration = ConfigurationInputs::capture(repo.path(), cargo_home.path())
            .expect("the current configuration must capture");
        let environment_error = verify_with_cargo_inputs(
            &runner(repo),
            inputs(repo),
            &stable_configuration,
            &fixture_drifted_environment(),
        )
        .expect_err("environment drift must refuse");
        assert!(matches!(
            environment_error,
            super::Error::Configuration { .. }
        ));
    }

    /// Postflight evidence and error contracts.
    mod error_contract {
        use super::super::{Drift, Error};
        use crate::failure::{FailureClass, InputStability};
        use crate::git::snapshot;
        use crate::model::repository::ObjectId;
        use core::error::Error as _;

        #[test]
        fn renders_both_drift_kinds() {
            let recorded = ObjectId::parse(&"a".repeat(40)).expect("the object ID must parse");
            let found = ObjectId::parse(&"b".repeat(40)).expect("the object ID must parse");
            assert!(
                Drift::Head { recorded, found }
                    .to_string()
                    .contains("HEAD moved")
            );
            assert!(
                Drift::Checkout { recorded, found }
                    .to_string()
                    .contains("checkout moved")
            );
        }

        #[test]
        fn a_snapshot_error_retains_its_contract() {
            let error = Error::from(snapshot::Error::Unresolvable { expression: "HEAD" });
            assert_eq!(error.class(), FailureClass::Repository);
            assert_eq!(error.stability(), InputStability::Drifted);
            assert!(error.source().is_some());
            assert!(error.to_string().contains("does not resolve"));
        }

        #[test]
        fn a_stale_error_has_no_source() {
            let recorded = ObjectId::parse(&"a".repeat(40)).expect("the object ID must parse");
            let found = ObjectId::parse(&"b".repeat(40)).expect("the object ID must parse");
            let error = Error::Stale {
                drift: Drift::Head { recorded, found },
            };
            assert!(error.source().is_none());
        }
    }

    mod inspect {
        use super::super::Drift;
        use super::{Linear, QueueRunner, inputs, inspect, runner, runner_error};
        use crate::git::command::Completion;
        use fixture_harness::scenario::{
            add_ignored, add_untracked, modify_tracked, stage_index_only,
        };

        #[test]
        fn finds_no_drift_in_an_untouched_repository() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = inputs(&linear.repo);
            let drift = inspect(&runner(&linear.repo), recorded).expect("the recheck must run");
            assert_eq!(drift, None);
        }

        #[test]
        fn retains_head_and_checkout_recheck_errors() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = inputs(&linear.repo);
            inspect(&QueueRunner::new(vec![Err(runner_error())]), recorded)
                .expect_err("a HEAD recheck error must propagate");
            inspect(
                &QueueRunner::new(vec![
                    Ok(Completion::Succeeded {
                        stdout: recorded.head().to_string(),
                    }),
                    Err(runner_error()),
                ]),
                recorded,
            )
            .expect_err("a checkout recheck error must propagate");
        }

        #[test]
        fn reports_a_moved_head() {
            let linear = Linear::build().expect("the scenario must build");
            let before = inputs(&linear.repo);
            linear
                .repo
                .write_file("late.txt", "late one\n")
                .expect("the file must be written");
            linear
                .repo
                .commit_all("Commit during the invocation")
                .expect("the commit must apply");
            let drift = inspect(&runner(&linear.repo), before)
                .expect("the recheck must run")
                .expect("a moved HEAD must drift");
            assert_eq!(drift.name(), "head");
            let moved = matches!(drift, Drift::Head { recorded, found } if recorded != found);
            assert!(moved, "the drift must name two different commits: {drift}");
        }

        #[test]
        fn reports_rewritten_tracked_bytes() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = inputs(&linear.repo);
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let drift = inspect(&runner(&linear.repo), recorded)
                .expect("the recheck must run")
                .expect("rewritten bytes must drift");
            assert_eq!(drift.name(), "checkout");
        }

        #[test]
        fn reports_an_untracked_addition() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = inputs(&linear.repo);
            add_untracked(&linear.repo).expect("the mutation must apply");
            let drift = inspect(&runner(&linear.repo), recorded)
                .expect("the recheck must run")
                .expect("an untracked addition must drift");
            assert_eq!(drift.name(), "checkout");
        }

        #[test]
        fn accepts_an_index_only_staging_made_during_the_invocation() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = inputs(&linear.repo);
            stage_index_only(&linear.repo).expect("the mutation must apply");
            let drift = inspect(&runner(&linear.repo), recorded).expect("the recheck must run");
            assert_eq!(
                drift, None,
                "index-only staging does not change the executed bytes"
            );
        }

        #[test]
        fn accepts_an_ignored_addition_made_during_the_invocation() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = inputs(&linear.repo);
            add_ignored(&linear.repo).expect("the mutation must apply");
            let drift = inspect(&runner(&linear.repo), recorded).expect("the recheck must run");
            assert_eq!(drift, None, "an ignored path is not executed source");
        }
    }

    mod verify {
        use super::{Linear, QueueRunner, inputs, runner, runner_error, verify};
        use crate::failure::{ExitStatus, FailureClass, InputStability};
        use crate::model::task::AggregateVerdict;
        use fixture_harness::scenario::modify_tracked;

        #[test]
        fn reports_stable_inputs() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = inputs(&linear.repo);
            let stability = verify(&runner(&linear.repo), recorded).expect("the recheck must run");
            assert_eq!(stability, InputStability::Stable);
        }

        #[test]
        fn retains_an_input_recheck_error() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = inputs(&linear.repo);
            verify(&QueueRunner::new(vec![Err(runner_error())]), recorded)
                .expect_err("an input recheck error must propagate");
        }

        #[test]
        fn refuses_a_changed_input_with_a_distinct_stale_failure() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = inputs(&linear.repo);
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let error =
                verify(&runner(&linear.repo), recorded).expect_err("a changed input must refuse");
            assert!(
                error.to_string().contains("drifted"),
                "unexpected rendering: {error}"
            );
            assert_eq!(error.class(), FailureClass::Repository);
            assert_eq!(error.stability(), InputStability::Drifted);
        }

        #[test]
        fn carries_the_exit_status_a_drifted_invocation_reports() {
            let linear = Linear::build().expect("the scenario must build");
            let recorded = inputs(&linear.repo);
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let error =
                verify(&runner(&linear.repo), recorded).expect_err("a changed input must refuse");
            assert_eq!(
                ExitStatus::Failed(error.class()),
                ExitStatus::of(AggregateVerdict::Passed, error.stability()),
                "a drifted invocation fails whatever its tasks concluded"
            );
        }
    }
}
