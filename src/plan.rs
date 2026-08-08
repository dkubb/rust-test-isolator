//! Task planning (ARCHITECTURE Section 9.1).
//!
//! Planning is pure and complete: it happens before the first child
//! process starts, so a late discovery or contract problem can never
//! leave a misleading partial success. Default mode expands every
//! deduplicated target into exactly one task carrying both contract
//! classes, because that task makes no coverage or mutation claim
//! (IDEA Section 5.4).
//!
//! The plan is canonically ordered by task identity, which is the
//! target's structured key plus the scope discriminator. Task IDs and
//! the final summary are therefore stable across scheduler completion
//! orders without any sorting step at the end.
//!
//! Planning also validates what execution assumes: every target has
//! contracts, the runner is the pinned version, and every task owns a
//! distinct output root. An invalid plan never starts.

#![expect(
    clippy::implicit_return,
    reason = "the planner uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible planning is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the planning pipeline from targets to validated plan"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each planning validation is one named single-call helper so the rules stay reviewable"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 9.1 names the plan; the planner keeps the documented spelling"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::contracts::inventory::{SUPPORTED_RUNNER, require_supported};
use crate::contracts::map::ContractMap;
use crate::contracts::public::ContractPair;
use crate::contracts::{inventory, selection};
use crate::evidence::digest::Encoder;
use crate::failure::FailureClass;
use crate::model::function::TargetFunction;
use crate::model::repository::{ToolName, ToolVersions};
use crate::model::task::{self, JobLimit, Task, TaskId, TaskScope};
use core::error;
use core::fmt;
use std::collections::BTreeSet;

/// The domain separator of one task's invocation-owned output root.
pub const TASK_ROOT_DOMAIN: &str = "rust-test-isolator/task-root";

/// One failure while planning an invocation.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the planning refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A target reached planning with no mapped contracts.
    MissingContracts {
        /// The target's owner-qualified rendering.
        qualified: String,
    },
    /// The pinned runner is absent or unsupported.
    Runner {
        /// The underlying version failure, rendered.
        detail: String,
    },
    /// A planned task contradicts the validated model.
    Model {
        /// The underlying model failure.
        source: task::Error,
    },
    /// Two planned tasks would own one output root.
    SharedOutputRoot {
        /// The repeated root name.
        root: String,
    },
    /// A planned selection cannot be projected exactly.
    Selection {
        /// The underlying projection failure.
        source: selection::Error,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Runner { .. } => FailureClass::Tooling,
            Self::Selection { source } => source.class(),
            Self::MissingContracts { .. } | Self::Model { .. } | Self::SharedOutputRoot { .. } => {
                FailureClass::Internal
            }
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingContracts { qualified } => {
                write!(f, "{qualified} reached planning with no mapped contracts")
            }
            Self::Runner { detail } => write!(f, "{detail}"),
            Self::Model { source } => write!(f, "the planned task is invalid: {source}"),
            Self::SharedOutputRoot { root } => {
                write!(f, "two planned tasks would own the output root {root}")
            }
            Self::Selection { source } => {
                write!(f, "the planned selection cannot be projected: {source}")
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
            Self::Model { source } => Some(source),
            Self::Selection { source } => Some(source),
            Self::MissingContracts { .. } | Self::Runner { .. } | Self::SharedOutputRoot { .. } => {
                None
            }
        }
    }
}

impl From<task::Error> for Error {
    #[inline]
    fn from(source: task::Error) -> Self {
        Self::Model { source }
    }
}

impl From<inventory::Error> for Error {
    #[inline]
    fn from(source: inventory::Error) -> Self {
        Self::Runner {
            detail: source.to_string(),
        }
    }
}

impl From<selection::Error> for Error {
    #[inline]
    fn from(source: selection::Error) -> Self {
        Self::Selection { source }
    }
}

/// One validated execution plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Every planned task in canonical identity order.
    tasks: Vec<Task>,
    /// The maximum number of outer tasks in flight.
    jobs: JobLimit,
    /// Whether scheduling stops after the first decisive failure.
    fail_fast: bool,
}

impl Plan {
    /// Every planned task in canonical identity order.
    #[inline]
    #[must_use]
    pub fn tasks(&self) -> &[Task] {
        &self.tasks
    }

    /// The maximum number of outer tasks in flight.
    #[inline]
    #[must_use]
    pub const fn jobs(&self) -> JobLimit {
        self.jobs
    }

    /// Whether scheduling stops after the first decisive failure.
    #[inline]
    #[must_use]
    pub const fn fail_fast(&self) -> bool {
        self.fail_fast
    }

    /// The number of planned tasks.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.tasks.len()
    }

    /// Whether the plan carries no task, which is the empty selection
    /// of IDEA Section 5.4.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
}

/// The invocation-owned output root name one task owns.
///
/// The name is a digest of the task identity, so it is stable across
/// runs, unique per task, and free of any character a filesystem or a
/// child process would have to quote.
#[inline]
#[must_use]
pub fn task_root_name(id: &TaskId) -> String {
    let mut encoder = Encoder::new();
    encoder.field(TASK_ROOT_DOMAIN);
    // The Cargo target is part of the digest because the qualified
    // rendering omits it: two packages may declare one module path and
    // one function name, and their tasks must still own distinct roots.
    encoder.field(&id.target.target.to_string());
    encoder.field(&id.target.qualified());
    encoder.field(id.discriminator.name());
    format!("task-{}", encoder.finish())
}

/// Expands every target into its default-mode task.
///
/// # Errors
///
/// Returns a refusal when a target has no mapped contracts, the pinned
/// runner is unsupported, a task contradicts the validated model, a
/// planned selection cannot be projected, or two tasks would own one
/// output root.
#[inline]
pub fn plan_default(
    targets: &[TargetFunction],
    contracts: &ContractMap,
    versions: &ToolVersions,
    jobs: JobLimit,
    fail_fast: bool,
) -> Result<Plan, Error> {
    let mut validate = |pair: &ContractPair| {
        selection::render(&selection::union(&pair.unit, &pair.property))
            .map(drop)
            .map_err(Error::from)
    };
    let mut build = |target, scope| Task::new(target, scope).map_err(Error::from);
    plan_default_with(
        targets,
        contracts,
        versions,
        jobs,
        fail_fast,
        &mut validate,
        &mut build,
    )
}

/// Selection validation used by the planner.
type SelectionValidator<'validate> = dyn FnMut(&ContractPair) -> Result<(), Error> + 'validate;

/// Task construction used by the planner.
type TaskBuilder<'build> = dyn FnMut(TargetFunction, TaskScope) -> Result<Task, Error> + 'build;

/// Default planning with injectable invariant boundaries.
fn plan_default_with(
    targets: &[TargetFunction],
    contracts: &ContractMap,
    versions: &ToolVersions,
    jobs: JobLimit,
    fail_fast: bool,
    validate: &mut SelectionValidator<'_>,
    build: &mut TaskBuilder<'_>,
) -> Result<Plan, Error> {
    require_runner(versions)?;
    let mut tasks: Vec<Task> = Vec::with_capacity(targets.len());
    for target in targets {
        let pair = contracts
            .get(target.key())
            .ok_or_else(|| Error::MissingContracts {
                qualified: target.key().qualified(),
            })?;
        validate(pair)?;
        tasks.push(build(
            target.clone(),
            TaskScope::Test {
                unit: pair.unit.clone(),
                property: pair.property.clone(),
            },
        )?);
    }
    tasks.sort_by(|left, right| left.id().cmp(right.id()));
    require_owned_roots(&tasks)?;
    Ok(Plan {
        tasks,
        jobs,
        fail_fast,
    })
}

/// Refuses a tool table whose runner is absent or unsupported.
fn require_runner(versions: &ToolVersions) -> Result<(), Error> {
    let pinned = versions
        .version(ToolName::CargoNextest)
        .ok_or_else(|| Error::Runner {
            detail: format!("cargo-nextest is not pinned; {SUPPORTED_RUNNER} is required"),
        })?;
    Ok(require_supported(pinned)?)
}

/// Refuses a plan whose tasks would share an output root.
fn require_owned_roots(tasks: &[Task]) -> Result<(), Error> {
    let mut owned: BTreeSet<String> = BTreeSet::new();
    for task in tasks {
        let root = task_root_name(task.id());
        if !owned.insert(root.clone()) {
            return Err(Error::SharedOutputRoot { root });
        }
    }
    Ok(())
}

#[cfg(test)]
/// Planning tests: the one-task-per-target expansion, the canonical
/// order, and the validations an invalid plan must not survive,
/// grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {
    mod boundary_contract {
        use crate::contracts::{inventory, selection};
        use crate::failure::FailureClass;
        use crate::model::task;
        use crate::plan::Error;
        use core::error::Error as _;

        #[test]
        fn error_variants_retain_their_classes_sources_and_renderings() {
            let errors = [
                Error::MissingContracts {
                    qualified: "model::run".to_owned(),
                },
                Error::from(inventory::Error::UnsupportedRunner {
                    expected: "1.0.0",
                    found: "2.0.0".to_owned(),
                }),
                Error::from(task::Error::Empty { domain: "task" }),
                Error::SharedOutputRoot {
                    root: "task-duplicate".to_owned(),
                },
                Error::from(selection::Error::EmptySelection),
            ];
            let classes = [
                FailureClass::Internal,
                FailureClass::Tooling,
                FailureClass::Internal,
                FailureClass::Internal,
                FailureClass::Contract,
            ];
            for (position, (error, class)) in errors.into_iter().zip(classes).enumerate() {
                assert_eq!(error.class(), class);
                assert_eq!(error.source().is_some(), matches!(position, 2 | 4));
                assert!(!error.to_string().is_empty());
            }
        }
    }

    use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
    use crate::contracts::map::{ContractMap, map_all};
    use crate::model::function::{
        CargoTarget, CfgActivity, FunctionId, FunctionKey, Identifier, ModulePath, Owner,
        PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::{RepositoryPath, ToolName, ToolVersions, Version};
    use crate::model::task::JobLimit;
    use core::num::NonZeroUsize;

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

    /// The parsed fixture inventory.
    fn inventory() -> TestInventory {
        let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
        parse(BOTH_PACKAGES, &runner).expect("the document must parse")
    }

    /// A root-module key in the named package.
    fn key(package: &str, name: &str) -> FunctionKey {
        FunctionKey {
            target: CargoTarget {
                package: PackageName::parse(package).expect("the package must parse"),
                name: TargetName::parse(package).expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner: Owner::Free,
            name: Identifier::parse(name).expect("the name must parse"),
        }
    }

    /// A public target carrying the given key.
    fn target(package: &str, name: &str) -> TargetFunction {
        let id = FunctionId {
            key: key(package, name),
            file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
            span: SourceRange::new(0, 32).expect("the span must build"),
        };
        TargetFunction::new(id, Visibility::PublicContract, &CfgActivity::Active)
            .expect("an active function must become a target")
    }

    /// The contracts of the given targets.
    fn contracts(targets: &[TargetFunction]) -> ContractMap {
        let module: Vec<(FunctionKey, Visibility)> = targets
            .iter()
            .map(|found| (found.key().clone(), Visibility::PublicContract))
            .collect();
        map_all(targets, &module, &inventory()).expect("the targets must map")
    }

    /// The pinned tool table.
    fn versions() -> ToolVersions {
        ToolVersions::new(vec![
            (
                ToolName::Rustc,
                Version::parse("1.97.0").expect("the version must parse"),
            ),
            (
                ToolName::CargoNextest,
                Version::parse(SUPPORTED_RUNNER).expect("the version must parse"),
            ),
        ])
        .expect("the table must build")
    }

    /// The default job limit.
    fn jobs() -> JobLimit {
        JobLimit::new(NonZeroUsize::new(4).expect("four is non-zero")).expect("the limit is valid")
    }

    mod plan_default {
        use super::super::{Error, plan_default, plan_default_with};
        use super::{contracts, jobs, target, versions};
        use crate::cli::Mode;
        use crate::contracts::selection;
        use crate::failure::FailureClass;
        use crate::model::repository::{ToolName, ToolVersions, Version};
        use crate::model::task;

        #[test]
        fn creates_exactly_one_task_per_target() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);

            let plan = plan_default(&targets, &mapped, &versions(), jobs(), false)
                .expect("the plan must build");

            assert_eq!(plan.len(), 1);
        }

        #[test]
        fn carries_both_classes_in_one_default_task() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);

            let plan = plan_default(&targets, &mapped, &versions(), jobs(), false)
                .expect("the plan must build");

            let task = plan.tasks().first().expect("one task must be planned");
            assert_eq!(task.mode(), Mode::Test);
        }

        #[test]
        fn orders_tasks_by_canonical_identity() {
            let targets = vec![target("beta", "describe"), target("alpha", "describe")];
            let mapped = contracts(&targets);

            let plan = plan_default(&targets, &mapped, &versions(), jobs(), false)
                .expect("the plan must build");

            let ordered: Vec<String> = plan
                .tasks()
                .iter()
                .map(|task| task.id().target.target.package.to_string())
                .collect();
            assert_eq!(ordered, vec!["alpha".to_owned(), "beta".to_owned()]);
        }

        #[test]
        fn keeps_the_job_limit_and_fail_fast_policy() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);

            let plan = plan_default(&targets, &mapped, &versions(), jobs(), true)
                .expect("the plan must build");

            assert_eq!((plan.jobs().get(), plan.fail_fast()), (4, true));
        }

        #[test]
        fn plans_nothing_for_no_target() {
            let mapped = contracts(&[]);

            let plan = plan_default(&[], &mapped, &versions(), jobs(), false)
                .expect("the plan must build");

            assert!(plan.is_empty(), "an empty selection plans no task");
        }

        #[test]
        fn refuses_tasks_that_would_share_an_output_root() {
            let repeated = target("beta", "describe");
            let targets = vec![repeated.clone(), repeated];
            let mapped = contracts(&targets);

            let error = plan_default(&targets, &mapped, &versions(), jobs(), false)
                .expect_err("repeated tasks must not share an output root");

            assert!(matches!(error, Error::SharedOutputRoot { .. }));
        }

        #[test]
        fn retains_a_selection_validation_failure() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let mut refuse = |_pair: &_| {
                Err(Error::Selection {
                    source: selection::Error::EmptySelection,
                })
            };
            let mut unused_builder = |_target, _scope| {
                Err(Error::Model {
                    source: task::Error::Empty { domain: "unused" },
                })
            };

            let error = plan_default_with(
                &targets,
                &mapped,
                &versions(),
                jobs(),
                false,
                &mut refuse,
                &mut unused_builder,
            )
            .expect_err("a selection failure must propagate");

            assert!(matches!(error, Error::Selection { .. }));
        }

        #[test]
        fn retains_a_task_construction_failure() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let mut validate = |_pair: &_| Ok(());
            let mut refuse = |_target, _scope| {
                Err(Error::Model {
                    source: task::Error::Empty { domain: "injected" },
                })
            };

            let error = plan_default_with(
                &targets,
                &mapped,
                &versions(),
                jobs(),
                false,
                &mut validate,
                &mut refuse,
            )
            .expect_err("a task construction failure must propagate");

            assert!(matches!(error, Error::Model { .. }));
        }

        #[test]
        fn refuses_a_target_with_no_mapped_contracts() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&[]);

            let error = plan_default(&targets, &mapped, &versions(), jobs(), false)
                .expect_err("an unmapped target must refuse");

            assert!(
                error.to_string().contains("no mapped contracts"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_unpinned_runner() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let compiler_only = ToolVersions::new(vec![(
                ToolName::Rustc,
                Version::parse("1.97.0").expect("the version must parse"),
            )])
            .expect("the table must build");

            let error = plan_default(&targets, &mapped, &compiler_only, jobs(), false)
                .expect_err("an unpinned runner must refuse");

            assert!(
                error.to_string().contains("cargo-nextest is not pinned"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_unsupported_runner_version() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let older = ToolVersions::new(vec![
                (
                    ToolName::Rustc,
                    Version::parse("1.97.0").expect("the version must parse"),
                ),
                (
                    ToolName::CargoNextest,
                    Version::parse("0.9.121").expect("the version must parse"),
                ),
            ])
            .expect("the table must build");

            let error = plan_default(&targets, &mapped, &older, jobs(), false)
                .expect_err("an unsupported runner must refuse");

            assert_eq!(error.class(), FailureClass::Tooling);
        }

        #[test]
        fn reports_an_internal_class_for_a_missing_contract() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&[]);

            let error = plan_default(&targets, &mapped, &versions(), jobs(), false)
                .expect_err("an unmapped target must refuse");

            assert_eq!(error.class(), FailureClass::Internal);
        }
    }

    mod task_root_name {
        use super::super::task_root_name;
        use super::{contracts, jobs, target, versions};
        use crate::plan::plan_default;

        #[test]
        fn gives_every_task_its_own_stable_root() {
            let targets = vec![target("beta", "describe"), target("alpha", "describe")];
            let mapped = contracts(&targets);
            let plan = plan_default(&targets, &mapped, &versions(), jobs(), false)
                .expect("the plan must build");

            let roots: Vec<String> = plan
                .tasks()
                .iter()
                .map(|task| task_root_name(task.id()))
                .collect();

            assert_eq!(roots.len(), 2);
            assert_ne!(roots.first(), roots.get(1), "roots must be distinct");
        }

        #[test]
        fn reproduces_one_tasks_root_across_runs() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let plan = plan_default(&targets, &mapped, &versions(), jobs(), false)
                .expect("the plan must build");
            let task = plan.tasks().first().expect("one task must be planned");

            let first = task_root_name(task.id());
            let second = task_root_name(task.id());

            assert_eq!(first, second);
        }
    }
}
