//! Task planning (ARCHITECTURE Section 9.1).
//!
//! Planning is pure and complete: it happens before the first child
//! process starts, so a late discovery or contract problem can never
//! leave a misleading partial success. Default mode expands every
//! deduplicated target into exactly one task carrying every applicable
//! contract class, because that task makes no coverage or mutation claim
//! (IDEA Section 5.4).
//!
//! The plan is canonically ordered by task identity, which is the
//! target's structured key plus the scope discriminator. Task IDs and
//! the final summary are therefore stable across scheduler completion
//! orders without any sorting step at the end.
//!
//! Coverage mode expands the same target into one task per applicable
//! class, because a unit test must never supply incidental
//! coverage for a property claim or the reverse (IDEA Section 5.5).
//! The two tasks differ by discriminator, so they own distinct output
//! roots by construction and no profile state can be shared.
//!
//! Planning also validates what execution assumes: every target has
//! contracts, the runner is the pinned version, and every task owns a
//! distinct output root. Coverage additionally requires the pinned
//! branch-coverage toolchain, because the stable fallback silently
//! reports zero branches — indistinguishable from branch-free code —
//! so a plan that could not trust the branch dimension never starts.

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

use crate::adapters::mutation::{TargetSelection, TargetSelections};
use crate::contracts::map::ContractMap;
use crate::contracts::public::Contracts;
use crate::contracts::{inventory, selection};
use crate::failure::FailureClass;
use crate::model::digest::{Digest, Encoder};
use crate::model::function::TargetFunction;
use crate::model::repository::{ToolName, ToolProbe, ToolVersions};
use crate::model::task::{self, JobLimit, Task, TaskId, TaskScope};
use core::error;
use core::fmt;
use std::collections::BTreeSet;

/// The domain separator of one task's invocation-owned output root.
pub const TASK_ROOT_DOMAIN: &str = "rust-test-isolator/task-root";

/// The exact coverage-driver report proven by Stage 0.
pub(crate) const SUPPORTED_COVERAGE_DRIVER: &str = "cargo-llvm-cov 0.8.7";

/// The exact stable compiler report proven by Stage 0.
pub(crate) const SUPPORTED_COMPILER: &str = "rustc 1.98.1 (48a229cea 2026-09-01)";

/// The exact Cargo report whose resolver and configuration interfaces are used.
pub(crate) const SUPPORTED_CARGO: &str = "cargo 1.98.1 (797e8a9bc 2026-08-05)";

/// The exact Cargo selected by the branch-coverage toolchain.
pub(crate) const SUPPORTED_BRANCH_CARGO: &str = "cargo 1.100.0-nightly (b2e9d5f9d 2026-09-02)";

/// The exact test runner report proven by Stage 0.
pub(crate) const SUPPORTED_RUNNER_PROBE: &str = "cargo-nextest 0.9.122 (14513ce84 2026-01-14)";

/// The exact branch-coverage compiler report proven by Stage 0.
pub(crate) const SUPPORTED_BRANCH_COMPILER: &str = "rustc 1.100.0-nightly (2e2b193f8 2026-09-02)";

/// The exact mutation driver proven by Stage 0.
pub(crate) const SUPPORTED_MUTATION_DRIVER: &str = "cargo-mutants 27.1.0";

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
    /// Target-specific mutation proofs and requested targets differ.
    MutationSelection {
        /// The exact mismatch.
        detail: String,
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
            Self::MissingContracts { .. }
            | Self::Model { .. }
            | Self::MutationSelection { .. }
            | Self::SharedOutputRoot { .. } => FailureClass::Internal,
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
            Self::MutationSelection { detail } => {
                write!(f, "mutation target selection is invalid: {detail}")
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
            Self::MissingContracts { .. }
            | Self::MutationSelection { .. }
            | Self::Runner { .. }
            | Self::SharedOutputRoot { .. } => None,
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

/// Proof that coverage planning accepted the exact Stage 0 tool probes.
///
/// The type has no public constructor and intentionally implements none of
/// `Clone`, `Copy`, or `Default`: downstream coverage claims must borrow the
/// one proof minted for this invocation rather than manufacture or duplicate
/// one independently.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CoverageCapability {
    /// Keeps construction private without adding runtime payload.
    _seal: (),
}

/// One coverage plan paired with proof of its exact Stage 0 tool policy.
///
/// Both fields are private so the capability can only enter the process by
/// successfully calling [`plan_coverage`]. The scheduler and coverage judge
/// borrow their respective views from the same invocation-owned carrier.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CoveragePlan {
    /// The validated tasks and scheduling policy.
    plan: Plan,
    /// Proof that the exact coverage probes passed policy.
    capability: CoverageCapability,
}

impl CoveragePlan {
    /// The validated plan the scheduler consumes.
    #[inline]
    #[must_use]
    pub(crate) const fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Proof the coverage attribution and judgment boundaries consume.
    #[inline]
    #[must_use]
    pub(crate) const fn capability(&self) -> &CoverageCapability {
        &self.capability
    }
}

/// One mutation plan retaining its complete listing-selection authority.
///
/// The initial listing, global proof, and every nonempty target proof bind
/// later outcome execution to the same executor, root, and aggregate budget.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MutationPlan {
    /// The independently classed tasks and scheduling policy.
    plan: Plan,
    /// The full listing authority those exact tasks may consume.
    selections: TargetSelections,
}

impl MutationPlan {
    /// The validated plan the scheduler consumes.
    #[inline]
    #[must_use]
    pub(crate) const fn plan(&self) -> &Plan {
        &self.plan
    }

    /// The complete listing authority retained for every planned task.
    #[inline]
    #[must_use]
    pub(crate) const fn selections(&self) -> &TargetSelections {
        &self.selections
    }

    /// The exact target selection and listing authority bound to one task.
    #[inline]
    #[must_use]
    pub(crate) fn selection(&self, task: &TaskId) -> Option<(&TargetSelection, &TargetSelections)> {
        if !self.plan.tasks().iter().any(|planned| planned.id() == task) {
            return None;
        }
        self.selections
            .get(&task.target)
            .map(|selection| (selection, &self.selections))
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
    format!("task-{}", task_root_digest(id))
}

/// The exact digest carried by one task's canonical output root.
pub(crate) fn task_root_digest(id: &TaskId) -> Digest {
    let mut encoder = Encoder::new();
    encoder.field(TASK_ROOT_DOMAIN);
    // The Cargo target is part of the digest because the qualified
    // rendering omits it: two packages may declare one module path and
    // one function name, and their tasks must still own distinct roots.
    encoder.field(&id.target.target.to_string());
    encoder.field(&id.target.qualified());
    encoder.field(id.discriminator.name());
    encoder.finish()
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
    contract_map: &ContractMap,
    versions: &ToolVersions,
    jobs: JobLimit,
    fail_fast: bool,
) -> Result<Plan, Error> {
    let mut validate = |mapped: &Contracts| {
        let mut tests = mapped.unit().tests().collect::<Vec<_>>();
        if let Some(property) = mapped.property() {
            tests.extend(property.tests());
        }
        selection::render(&tests).map(drop).map_err(Error::from)
    };
    let mut build = |target, scope| Task::new(target, scope).map_err(Error::from);
    plan_default_with(
        targets,
        contract_map,
        versions,
        jobs,
        fail_fast,
        &mut validate,
        &mut build,
    )
}

/// Selection validation used by the planner.
type SelectionValidator<'validate> = dyn FnMut(&Contracts) -> Result<(), Error> + 'validate;

/// Task construction used by the planner.
type TaskBuilder<'build> = dyn FnMut(TargetFunction, TaskScope) -> Result<Task, Error> + 'build;

/// Default planning with injectable invariant boundaries.
fn plan_default_with(
    targets: &[TargetFunction],
    contract_map: &ContractMap,
    versions: &ToolVersions,
    jobs: JobLimit,
    fail_fast: bool,
    validate: &mut SelectionValidator<'_>,
    build: &mut TaskBuilder<'_>,
) -> Result<Plan, Error> {
    require_common_tools(versions)?;
    let mut tasks: Vec<Task> = Vec::with_capacity(targets.len());
    for target in targets {
        let mapped = contract_map
            .get(target.key())
            .ok_or_else(|| Error::MissingContracts {
                qualified: target.key().qualified(),
            })?;
        validate(mapped)?;
        let scope = match mapped {
            Contracts::UnitOnly { unit } => TaskScope::TestUnit { unit: unit.clone() },
            Contracts::UnitAndProperty { unit, property } => TaskScope::TestUnitAndProperty {
                unit: unit.clone(),
                property: property.clone(),
            },
        };
        tasks.push(build(target.clone(), scope)?);
    }
    tasks.sort_by(|left, right| left.id().cmp(right.id()));
    require_owned_roots(&tasks)?;
    Ok(Plan {
        tasks,
        jobs,
        fail_fast,
    })
}

/// Expands every target into its applicable coverage-class tasks.
///
/// # Errors
///
/// Returns a refusal when a target has no mapped contracts, the pinned
/// runner or coverage tools are absent or unsupported, a task
/// contradicts the validated model, a planned selection cannot be
/// projected, or two tasks would own one output root.
#[inline]
pub(crate) fn plan_coverage(
    targets: &[TargetFunction],
    contract_map: &ContractMap,
    versions: &ToolVersions,
    jobs: JobLimit,
    fail_fast: bool,
) -> Result<CoveragePlan, Error> {
    let mut validate = |mapped: &Contracts| {
        selection::render(&mapped.unit().tests().collect::<Vec<_>>())?;
        if let Some(property) = mapped.property() {
            selection::render(&property.tests().collect::<Vec<_>>())?;
        }
        Ok(())
    };
    let mut build = |target, scope| Task::new(target, scope).map_err(Error::from);
    plan_coverage_with(
        targets,
        contract_map,
        versions,
        jobs,
        fail_fast,
        &mut validate,
        &mut build,
    )
}

/// Coverage planning with injectable invariant boundaries.
fn plan_coverage_with(
    targets: &[TargetFunction],
    contract_map: &ContractMap,
    versions: &ToolVersions,
    jobs: JobLimit,
    fail_fast: bool,
    validate: &mut SelectionValidator<'_>,
    build: &mut TaskBuilder<'_>,
) -> Result<CoveragePlan, Error> {
    require_common_tools(versions)?;
    let capability = require_coverage_tools(versions)?;
    let mut tasks: Vec<Task> = Vec::new();
    for target in targets {
        let mapped = contract_map
            .get(target.key())
            .ok_or_else(|| Error::MissingContracts {
                qualified: target.key().qualified(),
            })?;
        validate(mapped)?;
        tasks.push(build(
            target.clone(),
            TaskScope::CoverageUnit {
                unit: mapped.unit().clone(),
            },
        )?);
        if let Some(property) = mapped.property() {
            tasks.push(build(
                target.clone(),
                TaskScope::CoverageProperty {
                    property: property.clone(),
                },
            )?);
        }
    }
    tasks.sort_by(|left, right| left.id().cmp(right.id()));
    require_owned_roots(&tasks)?;
    Ok(CoveragePlan {
        plan: Plan {
            tasks,
            jobs,
            fail_fast,
        },
        capability,
    })
}

/// Expands every target into its independently selected mutation tasks.
///
/// # Errors
///
/// Returns a refusal when tools, contracts, target proofs, or task
/// identities are unusable.
#[inline]
pub(crate) fn plan_mutation(
    targets: &[TargetFunction],
    contract_map: &ContractMap,
    versions: &ToolVersions,
    selections: TargetSelections,
    jobs: JobLimit,
    fail_fast: bool,
) -> Result<MutationPlan, Error> {
    require_common_tools(versions)?;
    require_exact_probe(
        versions,
        ToolName::CargoMutants,
        SUPPORTED_MUTATION_DRIVER,
        "mutation",
    )?;
    let requested = targets
        .iter()
        .map(TargetFunction::key)
        .collect::<BTreeSet<_>>();
    for selection in selections.targets() {
        if !requested.contains(selection.target()) {
            return Err(Error::MutationSelection {
                detail: format!(
                    "{} was proven but not requested",
                    selection.target().qualified()
                ),
            });
        }
    }
    let mut tasks = Vec::new();
    for target in targets {
        if selections.get(target.key()).is_none() {
            return Err(Error::MutationSelection {
                detail: format!("{} was requested without a proof", target.key().qualified()),
            });
        }
        let mapped = contract_map
            .get(target.key())
            .ok_or_else(|| Error::MissingContracts {
                qualified: target.key().qualified(),
            })?;
        selection::render(&mapped.unit().tests().collect::<Vec<_>>())?;
        if let Some(property) = mapped.property() {
            selection::render(&property.tests().collect::<Vec<_>>())?;
        }
        tasks.push(Task::new(
            target.clone(),
            TaskScope::MutationUnit {
                unit: mapped.unit().clone(),
            },
        )?);
        if let Some(property) = mapped.property() {
            tasks.push(Task::new(
                target.clone(),
                TaskScope::MutationProperty {
                    property: property.clone(),
                },
            )?);
        }
    }
    tasks.sort_by(|left, right| left.id().cmp(right.id()));
    require_owned_roots(&tasks)?;
    Ok(MutationPlan {
        plan: Plan {
            tasks,
            jobs,
            fail_fast,
        },
        selections,
    })
}

/// Refuses a tool table that cannot support a trustworthy coverage
/// verdict.
///
/// Both the coverage driver and the pinned branch-coverage toolchain
/// are required: without the second, every branch array is empty and
/// the branch dimension would silently pass.
fn require_coverage_tools(versions: &ToolVersions) -> Result<CoverageCapability, Error> {
    require_exact_probe(
        versions,
        ToolName::CargoBranchCoverage,
        SUPPORTED_BRANCH_CARGO,
        "coverage",
    )?;
    require_exact_probe(
        versions,
        ToolName::CargoLlvmCov,
        SUPPORTED_COVERAGE_DRIVER,
        "coverage",
    )?;
    require_exact_probe(
        versions,
        ToolName::RustcBranchCoverage,
        SUPPORTED_BRANCH_COMPILER,
        "coverage",
    )?;
    Ok(CoverageCapability { _seal: () })
}

/// Refuses an absent, semver-only, or drifted exact tool probe.
fn require_exact_probe(
    versions: &ToolVersions,
    tool: ToolName,
    supported: &'static str,
    mode: &'static str,
) -> Result<(), Error> {
    let expected = ToolProbe::parse(tool, supported).map_err(|source| Error::Runner {
        detail: format!("the supported {tool} probe is unusable: {source}"),
    })?;
    let Some(found) = versions.exact(tool) else {
        return Err(Error::Runner {
            detail: format!(
                "{tool} has no exact probe; expected {supported:?}, so {mode} mode cannot trust its verdict"
            ),
        });
    };
    if found == &expected {
        return Ok(());
    }
    Err(Error::Runner {
        detail: format!(
            "{tool} reported version {} with build {}; expected {supported:?}, so {mode} mode cannot trust its verdict",
            found.version(),
            found.build().unwrap_or("(no build metadata)")
        ),
    })
}

/// Refuses a tool table without a matching exact Cargo/compiler pair and runner.
///
/// # Errors
///
/// Returns a tooling refusal for missing, drifted, or mixed tool identities.
pub(crate) fn require_common_tools(versions: &ToolVersions) -> Result<(), Error> {
    let (cargo, compiler) = if versions
        .version(ToolName::Rustc)
        .is_some_and(|version| version.pre_release.is_some())
    {
        (SUPPORTED_BRANCH_CARGO, SUPPORTED_BRANCH_COMPILER)
    } else {
        (SUPPORTED_CARGO, SUPPORTED_COMPILER)
    };
    require_exact_probe(versions, ToolName::Cargo, cargo, "every")?;
    require_exact_probe(versions, ToolName::Rustc, compiler, "every")?;
    require_exact_probe(
        versions,
        ToolName::CargoNextest,
        SUPPORTED_RUNNER_PROBE,
        "every",
    )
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
    use crate::contracts::public::Contracts;
    use crate::model::contract::{ClassTag, ContractSet, TestClass};
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier, ModulePath,
        Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::{RepositoryPath, ToolName, ToolProbe, ToolVersions, Version};
    use crate::model::task::JobLimit;
    use core::num::NonZeroUsize;
    use core::slice::from_ref;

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
    pub(super) fn target(package: &str, name: &str) -> TargetFunction {
        let id = FunctionId {
            key: key(package, name),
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

    /// The contracts of the given targets.
    pub(super) fn contracts(targets: &[TargetFunction]) -> ContractMap {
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
        map_all(targets, &module, &inventory()).expect("the targets must map")
    }

    /// A unit-only contract map derived from one complete fixture target.
    fn unit_only(target: &TargetFunction) -> ContractMap {
        let complete = contracts(from_ref(target));
        let unit = complete
            .get(target.key())
            .expect("the target must map")
            .unit()
            .clone();
        ContractMap::fixture(vec![(target.key().clone(), Contracts::UnitOnly { unit })])
    }

    /// A contract map whose requested class spans two packages.
    fn mixed_packages(target: &TargetFunction, class: TestClass) -> ContractMap {
        let complete = contracts(from_ref(target));
        let mapped = complete.get(target.key()).expect("the target must map");
        let unit = if class == TestClass::Unit {
            mixed_set(mapped.unit())
        } else {
            mapped.unit().clone()
        };
        let base_property = mapped
            .property()
            .expect("the fixture target must carry properties");
        let property = if class == TestClass::Property {
            mixed_set(base_property)
        } else {
            base_property.clone()
        };
        ContractMap::fixture(vec![(
            target.key().clone(),
            Contracts::UnitAndProperty { unit, property },
        )])
    }

    /// Duplicates one set's test identity into a foreign package.
    fn mixed_set<Class>(contract: &ContractSet<Class>) -> ContractSet<Class>
    where
        Class: ClassTag,
    {
        let local = contract
            .tests()
            .next()
            .expect("the contract set must be non-empty")
            .clone();
        let mut foreign = local.clone();
        foreign.binary.package = PackageName::parse("foreign").expect("the package must parse");
        ContractSet::union(
            contract.target().clone(),
            contract.prefixes().cloned().collect(),
            vec![local, foreign],
        )
        .expect("the cross-package fixture set must build")
    }

    /// The pinned stable tool table.
    pub(super) fn versions() -> ToolVersions {
        versions_with_common(super::SUPPORTED_CARGO, super::SUPPORTED_COMPILER)
    }

    /// A tool table with explicit common Cargo and compiler identities.
    pub(super) fn versions_with_common(cargo: &str, compiler: &str) -> ToolVersions {
        ToolVersions::from_probes(vec![
            ToolProbe::parse(ToolName::Cargo, cargo).expect("the Cargo probe must parse"),
            ToolProbe::parse(ToolName::Rustc, compiler).expect("the compiler probe must parse"),
            ToolProbe::parse(
                ToolName::CargoNextest,
                "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
            )
            .expect("the runner probe must parse"),
        ])
        .expect("the table must build")
    }

    /// The default job limit.
    pub(super) fn jobs() -> JobLimit {
        JobLimit::new(NonZeroUsize::new(4).expect("four is non-zero")).expect("the limit is valid")
    }

    mod plan_default {
        use super::super::{Error, plan_default, plan_default_with};
        use super::{contracts, jobs, target, unit_only, versions};
        use crate::cli::Mode;
        use crate::contracts::selection;
        use crate::failure::FailureClass;
        use crate::model::repository::{ToolName, ToolProbe, ToolVersions};
        use crate::model::task::{self, Task, TaskScope};
        use core::slice::from_ref;

        #[test]
        fn accepts_the_required_stable_patch_release() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);

            let plan = plan_default(&targets, &mapped, &versions(), jobs(), false);

            assert_eq!(
                plan.err(),
                None,
                "the required stable patch release should plan"
            );
        }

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
        fn carries_unit_only_in_one_default_task() {
            let selected_target = target("beta", "describe");
            let mapped = unit_only(&selected_target);
            let targets = vec![selected_target];

            let plan = plan_default(&targets, &mapped, &versions(), jobs(), false)
                .expect("the unit-only plan must build");

            assert!(matches!(
                plan.tasks().first().map(Task::scope),
                Some(TaskScope::TestUnit { .. })
            ));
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
            let mapped = contracts(from_ref(&repeated));
            let targets = vec![repeated.clone(), repeated];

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
            let compiler_only = ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                    .expect("the Cargo probe must parse"),
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                    .expect("the compiler probe must parse"),
            ])
            .expect("the table must build");

            let error = plan_default(&targets, &mapped, &compiler_only, jobs(), false)
                .expect_err("an unpinned runner must refuse");

            assert!(
                error
                    .to_string()
                    .contains("cargo-nextest has no exact probe"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_unsupported_runner_version() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let older = ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                    .expect("the Cargo probe must parse"),
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                    .expect("the compiler probe must parse"),
                ToolProbe::parse(ToolName::CargoNextest, "cargo-nextest 0.9.121")
                    .expect("the runner probe must parse"),
            ])
            .expect("the table must build");

            let error = plan_default(&targets, &mapped, &older, jobs(), false)
                .expect_err("an unsupported runner must refuse");

            assert_eq!(error.class(), FailureClass::Tooling);
        }

        #[test]
        fn refuses_drifted_runner_build_at_the_same_semver() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let drifted = ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                    .expect("the Cargo probe must parse"),
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                    .expect("the compiler probe must parse"),
                ToolProbe::parse(
                    ToolName::CargoNextest,
                    "cargo-nextest 0.9.122 (aaaaaaaaa 2026-01-01)",
                )
                .expect("the runner probe must parse"),
            ])
            .expect("the table must build");

            let error = plan_default(&targets, &mapped, &drifted, jobs(), false)
                .expect_err("a same-semver runner build must refuse");

            assert_eq!(error.class(), FailureClass::Tooling);
        }

        #[test]
        fn refuses_drifted_compiler_build_at_the_same_semver() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let drifted = ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                    .expect("the Cargo probe must parse"),
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (aaaaaaaaa 2026-07-14)")
                    .expect("the compiler probe must parse"),
                ToolProbe::parse(
                    ToolName::CargoNextest,
                    "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                )
                .expect("the runner probe must parse"),
            ])
            .expect("the table must build");

            let error = plan_default(&targets, &mapped, &drifted, jobs(), false)
                .expect_err("a same-semver compiler build must refuse");

            assert_eq!(error.class(), FailureClass::Tooling);
        }

        #[test]
        fn refuses_a_plan_without_an_exact_cargo_probe() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let without_cargo = ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                    .expect("the compiler probe must parse"),
                ToolProbe::parse(
                    ToolName::CargoNextest,
                    "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                )
                .expect("the runner probe must parse"),
            ])
            .expect("the incomplete table must build");

            let error = plan_default(&targets, &mapped, &without_cargo, jobs(), false)
                .expect_err("Cargo itself must be pinned before planning");

            assert_eq!(error.class(), FailureClass::Tooling);
            assert!(error.to_string().contains("cargo has no exact probe"));
        }

        #[test]
        fn refuses_drifted_cargo_build_at_the_same_semver() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let drifted = ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (aaaaaaaaa 2026-06-30)")
                    .expect("the Cargo probe must parse"),
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                    .expect("the compiler probe must parse"),
                ToolProbe::parse(
                    ToolName::CargoNextest,
                    "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                )
                .expect("the runner probe must parse"),
            ])
            .expect("the table must build");

            let error = plan_default(&targets, &mapped, &drifted, jobs(), false)
                .expect_err("a same-semver Cargo build must refuse");

            assert_eq!(error.class(), FailureClass::Tooling);
            assert!(error.to_string().contains(super::super::SUPPORTED_CARGO));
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

    mod plan_coverage {
        use super::super::{Error, plan_coverage, plan_coverage_with, require_exact_probe};
        use super::{contracts, jobs, mixed_packages, target, unit_only, versions};
        use crate::cli::Mode;
        use crate::contracts::selection;
        use crate::failure::FailureClass;
        use crate::model::contract::TestClass;
        use crate::model::repository::{ToolName, ToolProbe, ToolVersions, Version};
        use crate::model::task;
        use core::slice::from_ref;

        /// Parses one exact fixture report.
        fn probe(tool: ToolName, report: &str) -> ToolProbe {
            ToolProbe::parse(tool, report).expect("the fixture report must parse")
        }

        /// A tool table carrying the given coverage reports.
        fn covered_with(driver: &str, compiler: &str) -> ToolVersions {
            covered_with_branch_cargo(super::super::SUPPORTED_BRANCH_CARGO, driver, compiler)
        }

        /// A coverage table carrying an explicit branch-toolchain Cargo report.
        fn covered_with_branch_cargo(
            branch_cargo: &str,
            driver: &str,
            compiler: &str,
        ) -> ToolVersions {
            ToolVersions::from_probes(vec![
                probe(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)"),
                probe(ToolName::CargoBranchCoverage, branch_cargo),
                probe(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)"),
                probe(
                    ToolName::CargoNextest,
                    "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                ),
                probe(ToolName::CargoLlvmCov, driver),
                probe(ToolName::RustcBranchCoverage, compiler),
            ])
            .expect("the table must build")
        }

        /// The exact Stage 0 coverage tool table.
        fn covered() -> ToolVersions {
            covered_with(
                super::super::SUPPORTED_COVERAGE_DRIVER,
                super::super::SUPPORTED_BRANCH_COMPILER,
            )
        }

        /// Plans with the given coverage reports and returns the refusal.
        fn refusal(driver: &str, compiler: &str) -> super::super::Error {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            plan_coverage(
                &targets,
                &mapped,
                &covered_with(driver, compiler),
                jobs(),
                false,
            )
            .expect_err("a drifted coverage probe must refuse")
        }

        #[test]
        fn accepts_exact_stage_zero_probes_for_two_tasks_per_target() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);

            let plan = plan_coverage(&targets, &mapped, &covered(), jobs(), false)
                .expect("the plan must build");

            assert_eq!(plan.plan().len(), 2);
            let _capability = plan.capability();
        }

        #[test]
        fn plans_only_unit_coverage_when_properties_do_not_apply() {
            let selected_target = target("beta", "describe");
            let mapped = unit_only(&selected_target);
            let targets = vec![selected_target];

            let plan = plan_coverage(&targets, &mapped, &covered(), jobs(), false)
                .expect("the unit-only coverage plan must build");

            let task = plan
                .plan()
                .tasks()
                .first()
                .expect("one coverage task must be planned");
            assert_eq!(plan.plan().len(), 1);
            assert_eq!(task.id().discriminator.name(), "coverage-unit");
        }

        #[test]
        fn refuses_an_unprojectable_unit_selection() {
            let selected_target = target("beta", "describe");
            let mapped = mixed_packages(&selected_target, TestClass::Unit);
            let targets = vec![selected_target];

            let error = plan_coverage(&targets, &mapped, &covered(), jobs(), false)
                .expect_err("a mixed-package unit selection must refuse");

            assert!(matches!(error, Error::Selection { .. }));
        }

        #[test]
        fn refuses_an_unprojectable_property_selection() {
            let selected_target = target("beta", "describe");
            let mapped = mixed_packages(&selected_target, TestClass::Property);
            let targets = vec![selected_target];

            let error = plan_coverage(&targets, &mapped, &covered(), jobs(), false)
                .expect_err("a mixed-package property selection must refuse");

            assert!(matches!(error, Error::Selection { .. }));
        }

        #[test]
        fn refuses_an_unpinned_runner_before_coverage_capability() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let compiler_only = ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                    .expect("the Cargo probe must parse"),
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                    .expect("the compiler probe must parse"),
            ])
            .expect("the table must build");

            let error = plan_coverage(&targets, &mapped, &compiler_only, jobs(), false)
                .expect_err("an unpinned runner must refuse");

            assert!(
                error
                    .to_string()
                    .contains("cargo-nextest has no exact probe")
            );
        }

        #[test]
        fn refuses_a_target_without_mapped_contracts() {
            let targets = vec![target("beta", "describe")];

            let error = plan_coverage(&targets, &contracts(&[]), &covered(), jobs(), false)
                .expect_err("an unmapped coverage target must refuse");

            assert!(matches!(error, Error::MissingContracts { .. }));
        }

        #[test]
        fn retains_injected_selection_and_task_failures() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let mut refuse_selection = |_pair: &_| {
                Err(Error::Selection {
                    source: selection::Error::EmptySelection,
                })
            };
            let mut unused_builder = |_target, _scope| {
                Err(Error::Model {
                    source: task::Error::Empty { domain: "unused" },
                })
            };
            let selection = plan_coverage_with(
                &targets,
                &mapped,
                &covered(),
                jobs(),
                false,
                &mut refuse_selection,
                &mut unused_builder,
            )
            .expect_err("a selection refusal must propagate");
            assert!(matches!(selection, Error::Selection { .. }));

            let mut validate = |_pair: &_| Ok(());
            let mut refuse_task = |_target, _scope| {
                Err(Error::Model {
                    source: task::Error::Empty { domain: "injected" },
                })
            };
            let task = plan_coverage_with(
                &targets,
                &mapped,
                &covered(),
                jobs(),
                false,
                &mut validate,
                &mut refuse_task,
            )
            .expect_err("a task refusal must propagate");
            assert!(matches!(task, Error::Model { .. }));
        }

        #[test]
        fn retains_a_second_task_construction_failure() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let mut validate = |_mapped: &_| Ok(());
            let mut refuse_property = |selected_target, scope| {
                if matches!(&scope, task::TaskScope::CoverageProperty { .. }) {
                    return Err(Error::Model {
                        source: task::Error::Empty {
                            domain: "injected property task",
                        },
                    });
                }
                task::Task::new(selected_target, scope).map_err(Error::from)
            };

            let error = plan_coverage_with(
                &targets,
                &mapped,
                &covered(),
                jobs(),
                false,
                &mut validate,
                &mut refuse_property,
            )
            .expect_err("the second task failure must propagate");

            assert!(matches!(error, Error::Model { .. }));
        }

        #[test]
        fn refuses_coverage_tasks_that_share_an_output_root() {
            let repeated = target("beta", "describe");
            let mapped = contracts(from_ref(&repeated));
            let targets = vec![repeated.clone(), repeated];

            let error = plan_coverage(&targets, &mapped, &covered(), jobs(), false)
                .expect_err("repeated coverage tasks must not share roots");

            assert!(matches!(error, Error::SharedOutputRoot { .. }));
        }

        #[test]
        fn refuses_an_unusable_supported_probe_declaration() {
            let error = require_exact_probe(
                &covered(),
                ToolName::CargoLlvmCov,
                "not a tool probe",
                "coverage",
            )
            .expect_err("an unusable supported probe must refuse");

            assert!(matches!(error, Error::Runner { .. }));
        }

        #[test]
        fn separates_the_two_classes_into_distinct_tasks() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);

            let plan = plan_coverage(&targets, &mapped, &covered(), jobs(), false)
                .expect("the plan must build");

            let kinds: Vec<&str> = plan
                .plan()
                .tasks()
                .iter()
                .map(|task| task.id().discriminator.name())
                .collect();
            assert_eq!(kinds, vec!["coverage-unit", "coverage-property"]);
        }

        #[test]
        fn plans_every_coverage_task_under_the_coverage_mode() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);

            let plan = plan_coverage(&targets, &mapped, &covered(), jobs(), false)
                .expect("the plan must build");

            assert!(
                plan.plan()
                    .tasks()
                    .iter()
                    .all(|task| task.mode() == Mode::Coverage),
                "every task belongs to coverage mode"
            );
        }

        #[test]
        fn gives_the_two_class_tasks_distinct_output_roots() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);

            let plan = plan_coverage(&targets, &mapped, &covered(), jobs(), false)
                .expect("the plan must build");

            let roots: Vec<String> = plan
                .plan()
                .tasks()
                .iter()
                .map(|task| super::super::task_root_name(task.id()))
                .collect();
            assert_ne!(
                roots.first(),
                roots.get(1),
                "no profile state may be shared between classes"
            );
        }

        #[test]
        fn refuses_a_plan_that_cannot_trust_the_branch_dimension() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);

            let error = plan_coverage(&targets, &mapped, &versions(), jobs(), false)
                .expect_err("an unpinned branch toolchain must refuse");

            assert!(
                error.to_string().contains("cannot trust its verdict"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_matching_semvers_without_exact_probe_evidence() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let declared = ToolVersions::new(vec![
                (
                    ToolName::CargoBranchCoverage,
                    Version::parse("1.100.0-nightly").expect("the version must parse"),
                ),
                (
                    ToolName::Rustc,
                    Version::parse("1.98.1").expect("the version must parse"),
                ),
                (
                    ToolName::CargoNextest,
                    Version::parse("0.9.122").expect("the version must parse"),
                ),
                (
                    ToolName::CargoLlvmCov,
                    Version::parse("0.8.7").expect("the version must parse"),
                ),
                (
                    ToolName::RustcBranchCoverage,
                    Version::parse("1.100.0-nightly").expect("the version must parse"),
                ),
            ])
            .expect("the declared table must build");

            let error = plan_coverage(&targets, &mapped, &declared, jobs(), false)
                .expect_err("semver equality alone must refuse");

            assert_eq!(error.class(), FailureClass::Tooling);
            assert!(error.to_string().contains("no exact probe"));
        }

        #[test]
        fn refuses_a_different_coverage_driver_version() {
            let error = refusal(
                "cargo-llvm-cov 0.8.8",
                super::super::SUPPORTED_BRANCH_COMPILER,
            );

            assert!(error.to_string().contains("cargo-llvm-cov 0.8.7"));
        }

        #[test]
        fn refuses_a_different_branch_cargo_version() {
            let targets = vec![target("beta", "describe")];
            let mapped = contracts(&targets);
            let versions = covered_with_branch_cargo(
                "cargo 1.99.0-nightly (b2e9d5f9d 2026-09-02)",
                super::super::SUPPORTED_COVERAGE_DRIVER,
                super::super::SUPPORTED_BRANCH_COMPILER,
            );

            let error = plan_coverage(&targets, &mapped, &versions, jobs(), false)
                .expect_err("a different coverage Cargo must refuse");

            assert!(error.to_string().contains("1.100.0-nightly"));
        }

        #[test]
        fn refuses_unexpected_coverage_driver_build_metadata() {
            let error = refusal(
                "cargo-llvm-cov 0.8.7 (deadbeef)",
                super::super::SUPPORTED_BRANCH_COMPILER,
            );

            assert!(error.to_string().contains("cargo-llvm-cov 0.8.7"));
        }

        #[test]
        fn refuses_a_different_branch_compiler_version() {
            let error = refusal(
                super::super::SUPPORTED_COVERAGE_DRIVER,
                "rustc 1.99.0-nightly (2e2b193f8 2026-09-02)",
            );

            assert!(error.to_string().contains("1.100.0-nightly"));
        }

        #[test]
        fn refuses_missing_branch_compiler_build_metadata() {
            let error = refusal(
                super::super::SUPPORTED_COVERAGE_DRIVER,
                "rustc 1.100.0-nightly",
            );

            assert!(error.to_string().contains("2e2b193f8 2026-09-02"));
        }

        #[test]
        fn refuses_drifted_build_metadata_at_the_same_nightly_semver() {
            let error = refusal(
                super::super::SUPPORTED_COVERAGE_DRIVER,
                "rustc 1.100.0-nightly (aaaaaaaaa 2026-05-01)",
            );

            assert!(error.to_string().contains("2e2b193f8 2026-09-02"));
        }
    }

    mod require_common_tools {
        use super::super::{
            SUPPORTED_BRANCH_CARGO, SUPPORTED_BRANCH_COMPILER, SUPPORTED_CARGO, SUPPORTED_COMPILER,
            require_common_tools,
        };
        use super::versions_with_common;

        #[test]
        fn accepts_only_matching_exact_stable_or_branch_coverage_pairs() {
            for (cargo, compiler, accepted) in [
                (SUPPORTED_CARGO, SUPPORTED_COMPILER, true),
                (SUPPORTED_BRANCH_CARGO, SUPPORTED_BRANCH_COMPILER, true),
                (SUPPORTED_CARGO, SUPPORTED_BRANCH_COMPILER, false),
                (SUPPORTED_BRANCH_CARGO, SUPPORTED_COMPILER, false),
                (
                    SUPPORTED_BRANCH_CARGO,
                    "rustc 1.100.0-nightly (aaaaaaaaa 2026-09-02)",
                    false,
                ),
                (
                    "cargo 1.100.0-nightly (aaaaaaaaa 2026-09-02)",
                    SUPPORTED_BRANCH_COMPILER,
                    false,
                ),
            ] {
                let versions = versions_with_common(cargo, compiler);

                assert_eq!(require_common_tools(&versions).is_ok(), accepted);
            }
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

    mod task_root_digest {
        use super::super::task_root_digest;
        use super::target;
        use crate::model::task::{TaskDiscriminator, TaskId};

        #[test]
        fn distinguishes_every_task_identity_component() {
            let baseline = TaskId {
                target: target("beta", "describe").key().clone(),
                discriminator: TaskDiscriminator::Test,
            };
            let different_target = TaskId {
                target: target("alpha", "describe").key().clone(),
                discriminator: TaskDiscriminator::Test,
            };
            let different_function = TaskId {
                target: target("beta", "summarize").key().clone(),
                discriminator: TaskDiscriminator::Test,
            };
            let different_class = TaskId {
                target: target("beta", "describe").key().clone(),
                discriminator: TaskDiscriminator::CoverageUnit,
            };

            assert_ne!(
                task_root_digest(&baseline),
                task_root_digest(&different_target)
            );
            assert_ne!(
                task_root_digest(&baseline),
                task_root_digest(&different_function)
            );
            assert_ne!(
                task_root_digest(&baseline),
                task_root_digest(&different_class)
            );
        }
    }
}

#[cfg(test)]
/// Property tests for planning, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "property tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "property tests live inline with the code under test"
)]
mod proptests {
    use crate::model::task::TaskDiscriminator;

    /// Every closed task discriminator in declaration order.
    const TASK_DISCRIMINATORS: [TaskDiscriminator; 5] = [
        TaskDiscriminator::Test,
        TaskDiscriminator::CoverageUnit,
        TaskDiscriminator::CoverageProperty,
        TaskDiscriminator::MutationUnit,
        TaskDiscriminator::MutationProperty,
    ];

    /// The `plan_default` contract.
    mod plan_default {
        use crate::model::task::JobLimit;
        use crate::plan::{SUPPORTED_BRANCH_CARGO, SUPPORTED_BRANCH_COMPILER, plan_default, tests};
        use core::num::NonZeroUsize;
        use proptest::bool::ANY as ANY_BOOL;
        use proptest::prelude::{prop_assert_eq, proptest};

        /// The greatest execution-policy job limit generated here.
        const MAX_JOBS: usize = 16;

        proptest! {
            #[test]
            fn accepts_either_exact_toolchain_for_every_execution_policy(
                generated_jobs in 1..=MAX_JOBS,
                fail_fast in ANY_BOOL,
                nightly in ANY_BOOL,
            ) {
                let targets = vec![tests::target("beta", "describe")];
                let mapped = tests::contracts(&targets);
                let job_limit = JobLimit::new(
                    NonZeroUsize::new(generated_jobs)
                        .expect("the generated job limit is non-zero"),
                )
                .expect("the generated job limit is valid");

                let versions = if nightly {
                    tests::versions_with_common(SUPPORTED_BRANCH_CARGO, SUPPORTED_BRANCH_COMPILER)
                } else {
                    tests::versions()
                };
                let plan = plan_default(
                    &targets,
                    &mapped,
                    &versions,
                    job_limit,
                    fail_fast,
                )
                .expect("either exact supported toolchain should plan");

                prop_assert_eq!((plan.jobs(), plan.fail_fast()), (job_limit, fail_fast));
            }
        }
    }

    /// The `task_root_name` contract.
    mod task_root_name {
        use super::TASK_DISCRIMINATORS;
        use crate::model::task::TaskId;
        use crate::plan::{task_root_digest, task_root_name, tests};
        use proptest::prelude::{prop_assert, prop_assert_eq, proptest};

        proptest! {
            #[test]
            fn renders_every_task_digest_as_one_safe_path_component(
                discriminator_index in 0..TASK_DISCRIMINATORS.len(),
            ) {
                let target = tests::target("beta", "describe");
                let discriminator = *TASK_DISCRIMINATORS
                    .get(discriminator_index)
                    .expect("the generated discriminator index is in bounds");
                let id = TaskId {
                    target: target.key().clone(),
                    discriminator,
                };

                let name = task_root_name(&id);
                let digest = task_root_digest(&id).to_string();

                prop_assert_eq!(&name, &format!("task-{digest}"));
                prop_assert!(
                    name.bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                );
            }
        }
    }

    /// The `task_root_digest` contract.
    mod task_root_digest {
        use super::TASK_DISCRIMINATORS;
        use crate::model::task::TaskId;
        use crate::plan::{task_root_digest, tests};
        use proptest::prelude::{prop_assert_ne, proptest};

        proptest! {
            #[test]
            fn distinguishes_every_pair_of_task_classes(
                left_index in 0..TASK_DISCRIMINATORS.len(),
                offset in 1..TASK_DISCRIMINATORS.len(),
            ) {
                let target = tests::target("beta", "describe");
                let shifted = left_index
                    .checked_add(offset)
                    .expect("two discriminator indices fit in usize");
                let right_index = if shifted < TASK_DISCRIMINATORS.len() {
                    shifted
                } else {
                    shifted
                        .checked_sub(TASK_DISCRIMINATORS.len())
                        .expect("the shifted index is at least the discriminator count")
                };
                let left = TaskId {
                    target: target.key().clone(),
                    discriminator: *TASK_DISCRIMINATORS
                        .get(left_index)
                        .expect("the generated left index is in bounds"),
                };
                let right = TaskId {
                    target: target.key().clone(),
                    discriminator: *TASK_DISCRIMINATORS
                        .get(right_index)
                        .expect("the derived right index is in bounds"),
                };

                prop_assert_ne!(task_root_digest(&left), task_root_digest(&right));
            }

            #[test]
            fn distinguishes_target_and_function_components_for_every_task_class(
                discriminator_index in 0..TASK_DISCRIMINATORS.len(),
            ) {
                let discriminator = *TASK_DISCRIMINATORS
                    .get(discriminator_index)
                    .expect("the generated discriminator index is in bounds");
                let baseline = TaskId {
                    target: tests::target("beta", "describe").key().clone(),
                    discriminator,
                };
                let different_target = TaskId {
                    target: tests::target("alpha", "describe").key().clone(),
                    discriminator,
                };
                let different_function = TaskId {
                    target: tests::target("beta", "summarize").key().clone(),
                    discriminator,
                };

                prop_assert_ne!(
                    task_root_digest(&baseline),
                    task_root_digest(&different_target),
                );
                prop_assert_ne!(
                    task_root_digest(&baseline),
                    task_root_digest(&different_function),
                );
            }
        }
    }
}
