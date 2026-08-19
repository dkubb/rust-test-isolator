//! The bounded execution state machine (ARCHITECTURE Section 9.2).
//!
//! The scheduler owns the plan's admission policy and nothing else:
//! what a task does is the runner's concern, and what a result means
//! is the model's. Without fail-fast every planned task reaches a
//! terminal state, so an invocation reports every failure it found
//! rather than only the first one a developer would have to fix before
//! seeing the next (IDEA Section 5.7).
//!
//! Concurrency is bounded by the job limit and carries no ordering:
//! outcomes are keyed by task identity and returned in canonical plan
//! order, so the summary is identical whatever order the children
//! finished in. `--jobs 1` is serial execution, which is a valid
//! inhabitant of the limit rather than a special case.
//!
//! A runner that fails before it can observe a child still produces a
//! terminal state: the diagnosis becomes a runner-failure refusal
//! with a blank observation, because a task that could not run has not
//! passed.
//!
//! With fail-fast, the first decisive failure closes admission and
//! requests cancellation, and the two withheld outcomes stay distinct
//! (IDEA Section 5.7): a task that was never admitted is `unstarted`,
//! while a task that was admitted and observed the cancellation before
//! starting its child is `cancelled`. Neither is a failure, so neither
//! re-triggers cancellation, and every planned task still reaches a
//! terminal state — total accounting does not weaken under fail-fast.

#![expect(
    clippy::implicit_return,
    reason = "the scheduler uses expression tails for readability"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each scheduling step is one named single-call helper so the policy stays reviewable"
)]

use crate::failure::FailureClass;
use crate::model::task::{
    Diagnostic, Observation, Task, TaskFailure, TaskOutcome, TerminalState, Withheld,
};
use crate::plan::Plan;
use crate::process::Cancellation;
use core::fmt;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;

/// One classified failure before a task produced an observation.
///
/// The broad class remains typed at the runner boundary, while the
/// diagnostic is bounded immediately so the scheduler can always
/// turn the refusal into terminal evidence.
#[expect(
    clippy::exhaustive_structs,
    reason = "a runner failure is exactly its class and bounded diagnostic: adding one must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerFailure {
    /// The broad failure class.
    pub class: FailureClass,
    /// The bounded diagnostic rendering.
    pub detail: Diagnostic,
}

impl RunnerFailure {
    /// Records one classified runner refusal.
    #[inline]
    #[must_use]
    pub fn new(class: FailureClass, detail: &str) -> Self {
        Self {
            class,
            detail: Diagnostic::bounded(detail),
        }
    }
}

/// What one task's execution produces.
///
/// A runner never returns a bare error: everything it can go wrong
/// with is either a terminal state or a diagnosis the scheduler turns
/// into one, so total accounting is structural.
pub trait TaskRunner: Sync + fmt::Debug {
    /// Runs one task to a terminal state, or reports why it could not
    /// be observed at all.
    ///
    /// # Errors
    ///
    /// Returns a classified bounded diagnosis when the task could
    /// not reach an observation.
    fn run(&self, task: &Task, cancellation: &Cancellation)
    -> Result<TerminalState, RunnerFailure>;
}

/// Runs every planned task to a terminal state.
///
/// Outcomes are returned in canonical plan order whatever order the
/// children completed in.
#[inline]
#[must_use]
pub fn run_all(plan: &Plan, runner: &dyn TaskRunner) -> Vec<TaskOutcome> {
    run_all_with_cancellation(plan, runner, &Cancellation::new())
}

/// Runs every planned task under caller-owned cancellation authority.
///
/// Interruption closes admission independently of fail-fast policy. The
/// borrowed authority remains available to the caller and every admitted
/// task for the complete scoped execution.
#[inline]
#[must_use]
pub fn run_all_with_cancellation(
    plan: &Plan,
    runner: &dyn TaskRunner,
    cancellation: &Cancellation,
) -> Vec<TaskOutcome> {
    let tasks = plan.tasks();
    let cursor = AtomicUsize::new(0);
    let collected: Mutex<Vec<TaskOutcome>> = Mutex::new(Vec::with_capacity(tasks.len()));
    let workers = usize::from(plan.jobs().get()).min(tasks.len().max(1));
    thread::scope(|scope| {
        for _worker in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = cursor.fetch_add(1, Ordering::SeqCst);
                    let Some(task) = tasks.get(index) else {
                        break;
                    };
                    let state = if cancellation.requested() {
                        TerminalState::Withheld {
                            reason: Withheld::Unstarted,
                        }
                    } else {
                        observed(runner, task, cancellation)
                    };
                    if plan.fail_fast() && decisive(&state) {
                        cancellation.request();
                    }
                    let outcome = TaskOutcome {
                        task: task.clone(),
                        state,
                    };
                    collect(&collected, outcome);
                }
            });
        }
    });
    let mut outcomes = into_collected(collected);
    outcomes.sort_by(|left, right| left.task.id().cmp(right.task.id()));
    outcomes
}

/// Adds one completed outcome to the shared collection.
fn collect(collected: &Mutex<Vec<TaskOutcome>>, outcome: TaskOutcome) {
    match collected.lock() {
        Ok(mut guard) => guard.push(outcome),
        Err(poisoned) => poisoned.into_inner().push(outcome),
    }
}

/// Recovers every collected outcome even when a worker poisoned the lock.
fn into_collected(collected: Mutex<Vec<TaskOutcome>>) -> Vec<TaskOutcome> {
    match collected.into_inner() {
        Ok(outcomes) => outcomes,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// The terminal state one task reached, turning a runner diagnosis
/// into a typed failure.
fn observed(runner: &dyn TaskRunner, task: &Task, cancellation: &Cancellation) -> TerminalState {
    match runner.run(task, cancellation) {
        Ok(state) => state,
        Err(failure) => diagnosed(failure),
    }
}

/// Whether one terminal state closes admission under fail-fast.
///
/// Only a task that produced a verdict is decisive: a withheld task
/// never ran, so it can neither pass nor cause further cancellation.
const fn decisive(state: &TerminalState) -> bool {
    matches!(*state, TerminalState::Failed { .. })
}

/// The terminal state of a task that never reached an observation.
fn diagnosed(failure: RunnerFailure) -> TerminalState {
    TerminalState::Failed {
        observation: Observation::blank(),
        failure: TaskFailure::RunnerFailure {
            class: failure.class,
            detail: failure.detail,
        },
    }
}

#[cfg(test)]
/// Scheduler tests: total accounting, canonical ordering, and bounded
/// admission, driven by injected results rather than timing, grouped
/// by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function after the fixtures they share"
)]
mod tests {
    use super::{RunnerFailure, TaskRunner, collect, into_collected, run_all};
    use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
    use crate::contracts::map::map_all;
    use crate::failure::FailureClass;
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier, ModulePath,
        Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::{RepositoryPath, ToolName, ToolProbe, ToolVersions, Version};
    use crate::model::task::{JobLimit, Observation, Task, TerminalState, Withheld};
    use crate::plan::{Plan, plan_default};
    use crate::process::Cancellation;
    use core::num::NonZeroUsize;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// An inventory in which both fixture packages carry a complete
    /// `describe` contract in both classes.
    const BOTH_PACKAGES: &str = r#"{"test-count":4,"rust-suites":{
        "alpha":{"package-name":"alpha","binary-id":"alpha","binary-name":"alpha","kind":"lib",
          "status":"listed","testcases":{
          "tests::describe::one_is_small":{"ignored":false,
            "filter-match":{"status":"matches"}},
          "proptests::describe::is_total":{"ignored":false,
            "filter-match":{"status":"matches"}}}},
        "beta":{"package-name":"beta","binary-id":"beta","binary-name":"beta","kind":"lib",
          "status":"listed","testcases":{
          "tests::describe::one_is_small":{"ignored":false,
            "filter-match":{"status":"matches"}},
          "proptests::describe::is_total":{"ignored":false,
            "filter-match":{"status":"matches"}}}}}}"#;

    /// A runner returning a fixed state and counting its calls.
    #[derive(Debug)]
    struct Fixed {
        /// How many tasks the runner observed.
        calls: AtomicUsize,
        /// Whether every task passes.
        passes: bool,
        /// The class carried when a task fails before observation.
        class: FailureClass,
    }

    impl Fixed {
        /// A runner whose tasks all pass or all fail.
        const fn new(passes: bool) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                passes,
                class: FailureClass::Tooling,
            }
        }

        /// A runner whose tasks fail in the given class.
        const fn failing(class: FailureClass) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                passes: false,
                class,
            }
        }
    }

    impl TaskRunner for Fixed {
        fn run(
            &self,
            _task: &Task,
            _cancellation: &Cancellation,
        ) -> Result<TerminalState, RunnerFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.passes {
                return Ok(TerminalState::Passed {
                    observation: Observation::blank(),
                });
            }
            Err(RunnerFailure::new(
                self.class,
                "the runner could not observe the task",
            ))
        }
    }

    /// A runner that reports every task cancelled without running it.
    #[derive(Debug)]
    struct Withholding;

    impl TaskRunner for Withholding {
        fn run(
            &self,
            _task: &Task,
            _cancellation: &Cancellation,
        ) -> Result<TerminalState, RunnerFailure> {
            Ok(TerminalState::Withheld {
                reason: Withheld::Cancelled,
            })
        }
    }

    /// A serial fake that injects interruption from its admitted task.
    #[derive(Debug)]
    struct Interrupting;

    impl TaskRunner for Interrupting {
        fn run(
            &self,
            _task: &Task,
            cancellation: &Cancellation,
        ) -> Result<TerminalState, RunnerFailure> {
            cancellation.interrupt();
            Ok(TerminalState::Withheld {
                reason: Withheld::Cancelled,
            })
        }
    }

    /// The parsed fixture inventory.
    fn inventory() -> TestInventory {
        let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
        parse(BOTH_PACKAGES, &runner).expect("the document must parse")
    }

    /// A public target for `describe` in the named package.
    fn target(package: &str) -> TargetFunction {
        let key = FunctionKey {
            target: CargoTarget {
                package: PackageName::parse(package).expect("the package must parse"),
                name: TargetName::parse(package).expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner: Owner::Free,
            name: Identifier::parse("describe").expect("the name must parse"),
        };
        let id = FunctionId {
            key,
            file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
            span: SourceRange::new(0, 32).expect("the span must build"),
        };
        TargetFunction::new(
            id,
            Visibility::PublicContract,
            ExplicitInputs::Present,
            &CfgActivity::Active,
        )
        .expect("an active function must become a target")
    }

    /// A plan over the named packages with the given job limit.
    fn plan(packages: &[&str], jobs: usize) -> Plan {
        planned(packages, jobs, false)
    }

    /// A plan over the named packages with the given job limit and
    /// fail-fast policy.
    fn planned(packages: &[&str], jobs: usize, fail_fast: bool) -> Plan {
        let targets: Vec<TargetFunction> = packages.iter().map(|name| target(name)).collect();
        let module: Vec<(FunctionKey, Visibility, ExplicitInputs)> = targets
            .iter()
            .map(|found| {
                (
                    found.key().clone(),
                    Visibility::PublicContract,
                    found.explicit_inputs(),
                )
            })
            .collect();
        let mapped = map_all(&targets, &module, &inventory()).expect("the targets must map");
        let versions = ToolVersions::from_probes(vec![
            ToolProbe::parse(ToolName::Cargo, "cargo 1.97.0 (c980f4866 2026-06-30)")
                .expect("the Cargo probe must parse"),
            ToolProbe::parse(ToolName::Rustc, "rustc 1.97.0 (2d8144b78 2026-07-07)")
                .expect("the compiler probe must parse"),
            ToolProbe::parse(
                ToolName::CargoNextest,
                "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
            )
            .expect("the runner probe must parse"),
        ])
        .expect("the table must build");
        let limit = JobLimit::new(NonZeroUsize::new(jobs).expect("the limit is non-zero"))
            .expect("the limit is valid");
        plan_default(&targets, &mapped, &versions, limit, fail_fast).expect("the plan must build")
    }

    mod run_all {
        use super::{
            Fixed, Interrupting, Mutex, Ordering, Withholding, collect, into_collected, plan,
            planned, run_all,
        };
        use crate::failure::FailureClass;
        use crate::model::task::{Observation, TaskFailure, TaskOutcome, TerminalState};
        use crate::process::{Cancellation, materialize_cancellation_poison};
        use std::thread;

        #[test]
        fn collects_one_completed_outcome() {
            let plan = plan(&["alpha"], 1);
            let task = plan
                .tasks()
                .first()
                .expect("the fixture plan must contain one task")
                .clone();
            let collected = Mutex::new(Vec::new());

            collect(
                &collected,
                TaskOutcome {
                    task,
                    state: TerminalState::Passed {
                        observation: Observation::blank(),
                    },
                },
            );

            assert_eq!(collected.into_inner().unwrap_or_default().len(), 1);
        }

        #[test]
        #[expect(
            clippy::panic,
            reason = "the fixture must poison the mutex to exercise the scheduler's refusal path"
        )]
        fn retains_an_outcome_in_a_poisoned_outcome_set() {
            let plan = plan(&["alpha"], 1);
            let task = plan
                .tasks()
                .first()
                .expect("the fixture plan must contain one task")
                .clone();
            let collected = Mutex::new(Vec::new());
            let poisoned = thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let _guard = collected.lock().expect("the fresh mutex must lock");
                        panic!("poison the fixture mutex");
                    })
                    .join()
            });
            assert!(poisoned.is_err());

            collect(
                &collected,
                TaskOutcome {
                    task,
                    state: TerminalState::Passed {
                        observation: Observation::blank(),
                    },
                },
            );

            let retained = collected
                .lock()
                .expect_err("the fixture mutex must remain poisoned")
                .into_inner();
            assert_eq!(retained.len(), 1);
            drop(retained);
        }

        #[test]
        #[expect(
            clippy::panic,
            reason = "the fixture must poison the mutex to exercise terminal recovery"
        )]
        fn recovers_collected_outcomes_from_a_poisoned_set() {
            let plan = plan(&["alpha"], 1);
            let task = plan
                .tasks()
                .first()
                .expect("the fixture plan must contain one task")
                .clone();
            let collected = Mutex::new(vec![TaskOutcome {
                task,
                state: TerminalState::Passed {
                    observation: Observation::blank(),
                },
            }]);
            let poisoned = thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let _guard = collected.lock().expect("the fresh mutex must lock");
                        panic!("poison the fixture mutex");
                    })
                    .join()
            });
            assert!(poisoned.is_err());

            let recovered = into_collected(collected);

            assert_eq!(recovered.len(), 1);
        }

        #[test]
        fn reaches_a_terminal_state_for_every_planned_task() {
            let plan = plan(&["alpha", "beta"], 4);
            let runner = Fixed::new(true);

            let outcomes = run_all(&plan, &runner);

            assert_eq!(outcomes.len(), plan.len());
        }

        #[test]
        fn returns_outcomes_in_canonical_plan_order() {
            let plan = plan(&["beta", "alpha"], 4);
            let runner = Fixed::new(true);

            let outcomes = run_all(&plan, &runner);

            let ordered: Vec<String> = outcomes
                .iter()
                .map(|outcome| outcome.task.id().target.target.package.to_string())
                .collect();
            assert_eq!(ordered, vec!["alpha".to_owned(), "beta".to_owned()]);
        }

        #[test]
        fn observes_every_task_exactly_once() {
            let plan = plan(&["alpha", "beta"], 4);
            let runner = Fixed::new(true);

            let outcomes = run_all(&plan, &runner);

            assert_eq!(
                (runner.calls.load(Ordering::SeqCst), outcomes.len()),
                (2, 2)
            );
        }

        #[test]
        fn runs_serially_under_a_job_limit_of_one() {
            let plan = plan(&["alpha", "beta"], 1);
            let runner = Fixed::new(true);

            let outcomes = run_all(&plan, &runner);

            assert_eq!(outcomes.len(), 2);
        }

        #[test]
        fn retains_each_runner_failure_class_in_the_terminal_state() {
            for class in [FailureClass::Tooling, FailureClass::Internal] {
                let plan = plan(&["alpha"], 4);
                let outcomes = run_all(&plan, &Fixed::failing(class));

                let observed = outcomes.first().map(|outcome| &outcome.state);

                assert!(
                    matches!(
                        observed,
                        Some(TerminalState::Failed {
                            failure: TaskFailure::RunnerFailure {
                                class: found,
                                ..
                            },
                            ..
                        }) if *found == class
                    ),
                    "the scheduler must retain {class}: {observed:?}"
                );
            }
        }

        #[test]
        fn aggregates_every_failure_rather_than_the_first() {
            let plan = plan(&["alpha", "beta"], 4);
            let runner = Fixed::new(false);

            let outcomes = run_all(&plan, &runner);

            assert!(
                outcomes.iter().all(|outcome| !outcome.state.is_passed()),
                "every task must report its own failure"
            );
        }

        #[test]
        fn withholds_unadmitted_tasks_after_the_first_decisive_failure() {
            let plan = planned(&["alpha", "beta"], 1, true);
            let runner = Fixed::new(false);

            let outcomes = run_all(&plan, &runner);

            let states: Vec<&str> = outcomes
                .iter()
                .map(|outcome| outcome.state.name())
                .collect();
            assert_eq!(states, vec!["failed", "unstarted"]);
        }

        #[test]
        fn admits_only_one_task_before_cancelling() {
            let plan = planned(&["alpha", "beta"], 1, true);
            let runner = Fixed::new(false);

            let outcomes = run_all(&plan, &runner);

            assert_eq!(
                (runner.calls.load(Ordering::SeqCst), outcomes.len()),
                (1, 2)
            );
        }

        #[test]
        fn still_reaches_a_terminal_state_for_every_planned_task() {
            let plan = planned(&["alpha", "beta"], 1, true);
            let runner = Fixed::new(false);

            let outcomes = run_all(&plan, &runner);

            assert_eq!(outcomes.len(), plan.len());
        }

        #[test]
        fn runs_every_task_without_fail_fast() {
            let plan = planned(&["alpha", "beta"], 1, false);
            let runner = Fixed::new(false);

            let outcomes = run_all(&plan, &runner);

            assert_eq!(
                (runner.calls.load(Ordering::SeqCst), outcomes.len()),
                (2, 2)
            );
        }

        #[test]
        fn keeps_a_cancelled_task_distinct_from_an_unstarted_one() {
            let plan = planned(&["alpha", "beta"], 1, true);
            let runner = Withholding;

            let outcomes = run_all(&plan, &runner);

            let states: Vec<&str> = outcomes
                .iter()
                .map(|outcome| outcome.state.name())
                .collect();
            assert_eq!(states, vec!["cancelled", "cancelled"]);
        }

        #[test]
        fn schedules_nothing_for_an_empty_plan() {
            let plan = plan(&[], 4);
            let runner = Fixed::new(true);

            let outcomes = run_all(&plan, &runner);

            assert!(outcomes.is_empty(), "an empty plan schedules no task");
        }

        #[test]
        fn closes_admission_after_an_injected_interrupt() {
            let plan = plan(&["alpha", "beta"], 1);
            let cancellation = Cancellation::new();

            let outcomes =
                super::super::run_all_with_cancellation(&plan, &Interrupting, &cancellation);

            let states: Vec<&str> = outcomes
                .iter()
                .map(|outcome| outcome.state.name())
                .collect();
            assert_eq!(states, vec!["cancelled", "unstarted"]);
            assert!(cancellation.interrupted());
        }

        #[test]
        fn interrupt_closes_admission_without_fail_fast() {
            let plan = plan(&["alpha", "beta"], 1);
            let runner = Fixed::new(true);
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let outcomes = super::super::run_all_with_cancellation(&plan, &runner, &cancellation);

            let states: Vec<&str> = outcomes
                .iter()
                .map(|outcome| outcome.state.name())
                .collect();
            assert_eq!(states, vec!["unstarted", "unstarted"]);
            assert_eq!(outcomes.len(), 2);
            assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
        }

        #[test]
        fn pre_requested_fail_fast_closes_admission_in_continue_mode() {
            let plan = plan(&["alpha", "beta"], 1);
            let runner = Fixed::new(true);
            let cancellation = Cancellation::new();
            cancellation.request();

            let outcomes = super::super::run_all_with_cancellation(&plan, &runner, &cancellation);

            let states: Vec<&str> = outcomes
                .iter()
                .map(|outcome| outcome.state.name())
                .collect();
            assert_eq!(states, vec!["unstarted", "unstarted"]);
            assert_eq!(outcomes.len(), 2);
            assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
        }

        #[test]
        fn poisoned_cancellation_closes_admission_in_continue_mode() {
            let plan = plan(&["alpha", "beta"], 1);
            let runner = Fixed::new(true);
            let cancellation = Cancellation::new();
            materialize_cancellation_poison(&cancellation);

            let outcomes = super::super::run_all_with_cancellation(&plan, &runner, &cancellation);

            let states: Vec<&str> = outcomes
                .iter()
                .map(|outcome| outcome.state.name())
                .collect();
            assert_eq!(states, vec!["unstarted", "unstarted"]);
            assert_eq!(outcomes.len(), 2);
            assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
        }
    }
}
