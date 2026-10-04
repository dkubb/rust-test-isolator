//! The isolated coverage adapter (ARCHITECTURE Section 10.2).
//!
//! One coverage task runs exactly one function's one test class, so
//! nothing another class or another target executed can contribute to
//! its profile. Isolation is structural rather than negotiated: each
//! task owns three disjoint paths — its `CARGO_TARGET_DIR`, which is
//! where the raw profiles live, its report path, and the selection it
//! runs — so concurrent tasks share no artifact state and no profile
//! variable has to be juggled.
//!
//! Branch coverage needs the unstable `-Z coverage-options=branch`
//! interface, so `--branch` is passed together with the pinned nightly
//! toolchain. That pin is load-bearing rather than cosmetic: without
//! it every branch array comes back empty and the branch summary reads
//! zero, which is indistinguishable from branch-free code, so a run
//! that could not prove its toolchain must not be read as a branch
//! verdict at all.
//!
//! The selection reaching the runner is the same prevalidated exact
//! filterset the default adapter uses, forwarded through
//! cargo-llvm-cov to nextest, with `--ignore-default-filter` so a
//! repository default filter cannot silently empty the profile.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible running is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the adapter lifecycle from paths to completed run"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring alloc for one collection adds no value"
)]

use crate::adapters::nextest;
use crate::build_cache::{Seed, reuse_dependencies};
use crate::contracts::selection::{self, IGNORE_DEFAULT_FILTER, render};
use crate::coverage::{self as coverage_model, TargetSpan};
use crate::dependency_seed::Artifacts;
use crate::failure::FailureClass;
use crate::git::blob::{self, TreeSources};
use crate::model::contract::TestId;
use crate::model::function::PackageName;
use crate::model::repository::{
    AbsolutePath, BuildConfiguration, ObjectId, RepositoryPath, ToolVersions,
};
use crate::model::task::{
    Diagnostic, FailedExit, Observation, Task, TaskFailure, TaskId, TaskOutcome, TaskScope,
    TerminalState, Withheld,
};
use crate::plan::{CoveragePlan, task_root_name};
use crate::process::{
    self, Cancellation, CancelledChild, ChildExecution, ChildRequest, ChildResult, Completion,
    Executor, StdoutCapture, cargo_environment, execute_cancellable,
};
#[cfg(test)]
use crate::process::{CancellableChildExecution, default_execute_cancellable};
#[cfg(test)]
use crate::scheduler::run_all;
use crate::scheduler::{RunnerFailure, TaskRunner, run_all_with_cancellation};
use core::error;
use core::fmt;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The program every coverage invocation runs through.
pub const PROGRAM: &str = "cargo";

/// The pinned toolchain branch coverage was proven on; the stable
/// fallback reports zero branches and must never be trusted.
pub const BRANCH_TOOLCHAIN: &str = "nightly-2026-09-03";

/// The environment variable that pins one child's toolchain.
pub const TOOLCHAIN_VARIABLE: &str = "RUSTUP_TOOLCHAIN";

/// The task-root child where Cargo writes artifacts and raw profiles.
const TARGET_DIRECTORY: &str = "target";

/// The task-root child where cargo-llvm-cov writes its export.
const REPORT_DIRECTORY: &str = "report";

/// The file name every task's export is written to inside its own
/// report directory.
pub const REPORT_FILE: &str = "coverage.json";

/// One failure while running a coverage task.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the coverage-adapter refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A child could not run.
    Child {
        /// The underlying process failure.
        source: process::Error,
    },
    /// The selection could not be projected.
    Selection {
        /// The underlying projection failure.
        source: selection::Error,
    },
    /// The workspace and task root overlap.
    InvalidTopology {
        /// The exact overlap that was refused.
        detail: &'static str,
    },
    /// The captured after tree has no UTF-8 source for a target.
    CapturedSource {
        /// The target path missing from the exact snapshot.
        path: RepositoryPath,
    },
    /// The captured after-tree source could not be read from Git.
    CapturedSourceRead {
        /// The exact Git source-read refusal.
        source: blob::Error,
    },
    /// A derived absolute input path cannot enter the path model.
    InputPath {
        /// The exact derived path that was refused.
        path: String,
        /// The underlying path-model refusal.
        detail: String,
    },
    /// A target's owned span does not address its captured source.
    TargetSpan {
        /// The exact span conversion refusal.
        source: coverage_model::Error,
    },
    /// One task-owned directory could not be created.
    Directory {
        /// The directory the adapter tried to create.
        directory: PathBuf,
        /// The rendered filesystem failure.
        detail: String,
    },
    /// The coverage run exited unsuccessfully, so no export exists.
    RunFailed {
        /// The rendered command.
        command: String,
        /// The child's unsuccessful exit.
        exit: FailedExit,
        /// The failed child's complete bounded output.
        observation: Box<Observation>,
    },
    /// A successful child produced coverage that could not be read or
    /// attributed under the pinned policy.
    Coverage {
        /// The exact coverage-model refusal.
        source: coverage_model::Error,
        /// The successful child's complete bounded output.
        observation: Box<Observation>,
    },
    /// A successful child did not leave a readable export.
    Report {
        /// The rendered command that claimed success.
        command: String,
        /// The expected export path.
        report: PathBuf,
        /// The rendered filesystem failure.
        detail: String,
        /// The successful child's complete bounded output.
        observation: Box<Observation>,
    },
    /// The task's scope is not a coverage scope.
    ForeignScope {
        /// The scope's mode name.
        mode: &'static str,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Child { source } => source.class(),
            Self::Selection { source } => source.class(),
            Self::CapturedSource { .. } | Self::TargetSpan { .. } => FailureClass::Repository,
            Self::CapturedSourceRead { source } => source.class(),
            Self::Coverage { .. }
            | Self::Directory { .. }
            | Self::Report { .. }
            | Self::RunFailed { .. } => FailureClass::Tooling,
            Self::ForeignScope { .. } | Self::InputPath { .. } | Self::InvalidTopology { .. } => {
                FailureClass::Internal
            }
        }
    }

    /// Recovers the completed child result from an error that owns one.
    ///
    /// Consuming the error keeps observation transfer under the
    /// adapter owner's control. Refusals raised before child completion
    /// carry no observation and return `None`.
    #[inline]
    #[must_use]
    pub(crate) fn into_child_result(self) -> Option<ChildResult> {
        match self {
            Self::Coverage { observation, .. } | Self::Report { observation, .. } => {
                Some(ChildResult {
                    completion: Completion::Succeeded,
                    observation: *observation,
                })
            }
            Self::RunFailed {
                exit, observation, ..
            } => Some(ChildResult {
                completion: Completion::Failed { exit },
                observation: *observation,
            }),
            Self::Child { .. }
            | Self::CapturedSource { .. }
            | Self::CapturedSourceRead { .. }
            | Self::Directory { .. }
            | Self::ForeignScope { .. }
            | Self::InputPath { .. }
            | Self::InvalidTopology { .. }
            | Self::Selection { .. }
            | Self::TargetSpan { .. } => None,
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Child { source } => write!(f, "{source}"),
            Self::Selection { source } => write!(f, "{source}"),
            Self::InvalidTopology { detail } => {
                write!(f, "the coverage context has invalid topology: {detail}")
            }
            Self::CapturedSource { path } => write!(
                f,
                "the captured after tree has no UTF-8 source for coverage target {path}"
            ),
            Self::CapturedSourceRead { source } => write!(f, "{source}"),
            Self::InputPath { path, detail } => {
                write!(f, "coverage input path {path} is unusable: {detail}")
            }
            Self::TargetSpan { source } | Self::Coverage { source, .. } => write!(f, "{source}"),
            Self::Directory { directory, detail } => write!(
                f,
                "the coverage directory {} could not be created: {detail}",
                directory.display()
            ),
            Self::RunFailed {
                command,
                exit,
                observation,
            } => {
                write!(
                    f,
                    "{command} exited with {exit} without producing a coverage export: {}",
                    observation.stderr().retained()
                )
            }
            Self::Report {
                command,
                report,
                detail,
                ..
            } => {
                write!(
                    f,
                    "{command} reported success but its export {} could not be read: {detail}",
                    report.display()
                )
            }
            Self::ForeignScope { mode } => {
                write!(f, "the coverage adapter cannot run a {mode} task")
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
            Self::Child { source } => Some(source),
            Self::Selection { source } => Some(source),
            Self::CapturedSourceRead { source } => Some(source),
            Self::Coverage { source, .. } | Self::TargetSpan { source } => Some(source),
            Self::CapturedSource { .. }
            | Self::Directory { .. }
            | Self::ForeignScope { .. }
            | Self::InputPath { .. }
            | Self::InvalidTopology { .. }
            | Self::Report { .. }
            | Self::RunFailed { .. } => None,
        }
    }
}

/// One isolated child paired with its source-level coverage judgment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskResult {
    /// The task produced one source-level coverage verdict.
    Observed {
        /// The exact child command that produced the export.
        command: String,
        /// The task-owned export path.
        report: PathBuf,
        /// The judged terminal state carrying the child observation.
        state: Box<TerminalState>,
        /// The human coverage rendering derived from the same analysis.
        summary: String,
    },
    /// The task was cancelled before its child started.
    Withheld {
        /// Why the task produced no observation or verdict.
        reason: Withheld,
    },
}

/// One sealed coverage plan paired with every task's execution input.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CoverageExecution {
    /// The exact captured after tree every target span derives from.
    after_tree: ObjectId,
    /// The sole plan and capability this execution borrows.
    plan: CoveragePlan,
    /// One isolated context and exact target span per planned task.
    inputs: BTreeMap<TaskId, (Context, TargetSpan)>,
}

/// One task's human report and exact child/export coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskReport {
    /// The exact child command that produced the report.
    command: String,
    /// The task-owned export path.
    report: PathBuf,
    /// The source-level human rendering.
    summary: String,
}

impl TaskReport {
    /// Records one completed task's exact child and report evidence.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn new(command: String, report: PathBuf, summary: String) -> Self {
        Self {
            command,
            report,
            summary,
        }
    }

    /// The exact child command that produced this report.
    #[inline]
    #[must_use]
    pub(crate) fn command(&self) -> &str {
        &self.command
    }

    /// The task-owned export path.
    #[inline]
    #[must_use]
    pub(crate) fn path(&self) -> &Path {
        &self.report
    }

    /// The source-level human rendering.
    #[inline]
    #[must_use]
    pub(crate) fn summary(&self) -> &str {
        &self.summary
    }

    /// The deterministic human rendering for standard error.
    #[inline]
    #[must_use]
    pub(crate) fn human(&self, task: &TaskId) -> String {
        format!(
            "rust-test-isolator: coverage task {task}\n\
             rust-test-isolator: coverage command {}\n\
             rust-test-isolator: coverage report {}\n\
             {}",
            self.command(),
            self.path().display(),
            self.summary()
        )
    }
}

/// Schedules one sealed coverage execution and retains every report.
#[derive(Debug)]
pub(crate) struct CoverageRunner<E> {
    /// The plan, capability, contexts, and target spans.
    execution: CoverageExecution,
    /// The child boundary every task runs through.
    executor: E,
    /// A completed instrumented build, never raw profiles or verification results.
    dependencies: Option<Artifacts>,
    /// Completed human reports keyed by canonical task identity.
    reports: Mutex<BTreeMap<TaskId, TaskReport>>,
}

/// A deterministic child seam used to instantiate generic production
/// runner code without naming a type inside the excluded test module.
#[cfg(test)]
#[derive(Debug)]
struct CoverageFixtureExecutor {
    /// The exact child result or process failure to replay.
    result: Result<ChildResult, process::Error>,
    /// An optional export written to the request's exact report path.
    export: Option<&'static str>,
}

#[cfg(test)]
impl Executor for CoverageFixtureExecutor {
    #[expect(
        clippy::expect_used,
        clippy::unwrap_in_result,
        reason = "the deterministic fake must fail immediately when its arranged report cannot be written"
    )]
    fn execute(&self, request: &ChildRequest) -> Result<ChildResult, process::Error> {
        if let Some(export) = self.export {
            let report = request
                .arguments
                .windows(2)
                .find(|pair| {
                    pair.first()
                        .is_some_and(|argument| argument == "--output-path")
                })
                .and_then(|pair| pair.get(1))
                .expect("the report argument must exist");
            fs::write(report, export).expect("the arranged export must be writable");
        }
        self.result.clone()
    }

    #[inline]
    fn execute_cancellable(
        &self,
        request: &ChildRequest,
        cancellation: &Cancellation,
    ) -> Result<CancellableChildExecution, process::Error> {
        default_execute_cancellable(self, request, cancellation)
    }
}

impl<E> CoverageRunner<E> {
    /// Builds one runner over a complete sealed execution.
    #[inline]
    #[must_use]
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the pipeline is the sole coverage-runner owner"
        )
    )]
    pub(crate) const fn new(
        execution: CoverageExecution,
        executor: E,
        dependencies: Option<Artifacts>,
    ) -> Self {
        Self {
            execution,
            executor,
            dependencies,
            reports: Mutex::new(BTreeMap::new()),
        }
    }

    /// Every completed report in canonical task order.
    ///
    /// # Errors
    ///
    /// Returns an internal refusal if a panicking worker poisoned the
    /// report collection.
    #[inline]
    pub(crate) fn reports(&self) -> Result<Vec<(TaskId, TaskReport)>, RunnerFailure> {
        let reports = self.reports.lock().map_err(|_poisoned| {
            RunnerFailure::new(
                FailureClass::Internal,
                "the coverage report lock was poisoned",
            )
        })?;
        Ok(reports.clone().into_iter().collect())
    }
}

impl<E: Executor + Sync> CoverageRunner<E> {
    /// Runs every task under the sealed plan's scheduling policy.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn run_all(&self) -> Vec<TaskOutcome> {
        run_all(self.execution.plan().plan(), self)
    }

    /// Runs every task under one caller-owned cancellation authority.
    #[inline]
    #[must_use]
    pub(crate) fn run_all_with_cancellation(
        &self,
        cancellation: &Cancellation,
    ) -> Vec<TaskOutcome> {
        run_all_with_cancellation(self.execution.plan().plan(), self, cancellation)
    }
}

impl<E: Executor + Sync> TaskRunner for CoverageRunner<E> {
    #[expect(
        clippy::create_dir,
        reason = "a dependency clone requires a new private task parent"
    )]
    fn run(
        &self,
        task: &Task,
        cancellation: &Cancellation,
    ) -> Result<TerminalState, RunnerFailure> {
        let (context, target) = self.execution.input(task.id()).ok_or_else(|| {
            RunnerFailure::new(
                FailureClass::Internal,
                "a coverage task owns no execution input",
            )
        })?;
        if let Some(dependencies) = &self.dependencies {
            if cancellation.requested() {
                return Ok(TerminalState::Withheld {
                    reason: Withheld::Cancelled,
                });
            }
            fs::create_dir(&context.task_root).map_err(|source| {
                let refusal = Error::Directory {
                    directory: context.task_root.clone(),
                    detail: source.to_string(),
                };
                RunnerFailure::new(refusal.class(), &refusal.to_string())
            })?;
            let _copied = dependencies.copy_to(&context.target_directory());
        }
        match verified_run(
            &self.executor,
            context,
            self.execution.plan(),
            task,
            target,
            cancellation,
        ) {
            Ok(TaskResult::Observed {
                command,
                report,
                state,
                summary,
            }) => {
                self.reports
                    .lock()
                    .map_err(|_poisoned| {
                        RunnerFailure::new(
                            FailureClass::Internal,
                            "the coverage report lock was poisoned",
                        )
                    })?
                    .insert(
                        task.id().clone(),
                        TaskReport {
                            command,
                            report,
                            summary,
                        },
                    );
                Ok(*state)
            }
            Ok(TaskResult::Withheld { reason }) => Ok(TerminalState::Withheld { reason }),
            Err(error) => {
                let class = error.class();
                let detail = error.to_string();
                match error.into_child_result() {
                    Some(ChildResult {
                        completion: Completion::Failed { exit },
                        observation,
                    }) => Ok(TerminalState::Failed {
                        observation,
                        failure: TaskFailure::ChildExit { exit },
                    }),
                    Some(ChildResult {
                        completion: Completion::Succeeded,
                        observation,
                    }) => Ok(TerminalState::Failed {
                        observation,
                        failure: TaskFailure::RunnerFailure {
                            class,
                            detail: Diagnostic::bounded(&detail),
                        },
                    }),
                    None => Err(RunnerFailure::new(class, &detail)),
                }
            }
        }
    }
}

impl CoverageExecution {
    /// Builds and reuses completed instrumented dependencies for this sealed execution.
    /// Failures leave the ordinary cold worker path authoritative.
    pub(crate) fn prepare_dependencies<E>(
        &self,
        executor: &E,
        seed: Option<&Seed>,
        tools: &ToolVersions,
        immutable_roots: &[PathBuf],
        cancellation: &Cancellation,
    ) -> Option<Artifacts>
    where
        E: Executor,
    {
        let (context, _span) = self.inputs.values().next()?;
        if cancellation.requested() {
            return None;
        }
        let instrumented_seed = seed.map(|cached| cached.for_coverage(tools, BRANCH_TOOLCHAIN));
        let planned = self.plan.plan().tasks();
        let target = context.lockfile.with_file_name("coverage-build-seed");
        if instrumented_seed.is_none() && fs::symlink_metadata(&target).is_ok() {
            return None;
        }
        reuse_dependencies(
            instrumented_seed.as_ref(),
            &target,
            cancellation,
            |prepared| {
                prepared.map_err(|_error| ())?;
                let mut arguments = vec![
                    "llvm-cov".to_owned(),
                    "nextest".to_owned(),
                    "--locked".to_owned(),
                    "--no-report".to_owned(),
                    "--no-cfg-coverage".to_owned(),
                    "--no-cfg-coverage-nightly".to_owned(),
                    "--branch".to_owned(),
                    "--target".to_owned(),
                    context.configuration.target.text().to_owned(),
                    "--cargo-profile".to_owned(),
                    context.configuration.profile.name().to_owned(),
                    "--config-file".to_owned(),
                    context
                        .nextest_configuration()
                        .to_string_lossy()
                        .into_owned(),
                    IGNORE_DEFAULT_FILTER.to_owned(),
                    "--no-tests".to_owned(),
                    "pass".to_owned(),
                    "-E".to_owned(),
                    "none()".to_owned(),
                ];
                let packages = planned
                    .iter()
                    .map(|task| &task.target().key().target.package)
                    .collect::<BTreeSet<_>>();
                for package in packages {
                    arguments.extend(["--package".to_owned(), package.to_string()]);
                }
                let mut environment = cargo_environment(&target, &context.lockfile);
                environment.push((TOOLCHAIN_VARIABLE.to_owned(), BRANCH_TOOLCHAIN.to_owned()));
                let request = ChildRequest {
                    program: PROGRAM.to_owned(),
                    arguments,
                    directory: context.workspace.clone(),
                    environment,
                    stdout_capture: StdoutCapture::Diagnostic,
                };
                let ChildExecution::Completed(child) =
                    execute_cancellable(executor, &request, cancellation).map_err(|_error| ())?
                else {
                    return Err(());
                };
                if !matches!(child.completion, Completion::Succeeded) || cancellation.requested() {
                    return Err(());
                }
                Ok(Artifacts::new(
                    target.clone(),
                    context.workspace.clone(),
                    immutable_roots.to_vec(),
                ))
            },
        )
        .ok()
    }

    /// Derives every task input from one exact captured after tree.
    ///
    /// # Errors
    ///
    /// Returns an error when a target source is absent, its span does
    /// not address those captured bytes, or derived roots overlap.
    #[inline]
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the pipeline is the sole captured-input owner"
        )
    )]
    pub(crate) fn from_snapshot(
        plan: CoveragePlan,
        snapshot: &TreeSources<'_>,
        workspace: &AbsolutePath,
        owned: &AbsolutePath,
        configuration: &BuildConfiguration,
    ) -> Result<Self, Error> {
        let mut sources: BTreeMap<RepositoryPath, String> = BTreeMap::new();
        let mut entries = Vec::with_capacity(plan.plan().len());
        for task in plan.plan().tasks() {
            let path = &task.target().id().file;
            let text = match sources.entry(path.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let source = snapshot
                        .after_source(path)
                        .map_err(|source| Error::CapturedSourceRead { source })?
                        .ok_or_else(|| Error::CapturedSource { path: path.clone() })?;
                    entry.insert(source)
                }
            };
            let file = input_path(workspace, &path.to_string())?;
            let root = input_path(owned, &task_root_name(task.id()))?;
            let lockfile = PathBuf::from(owned.to_string()).join("Cargo.lock");
            let context = Context::new(workspace, &root, &lockfile, configuration)?;
            let target = TargetSpan::of(file, text, task.target().id().span)
                .map_err(|cause| Error::TargetSpan { source: cause })?;
            entries.push((task.id().clone(), context, target));
        }
        Self::new(snapshot.after_tree(), plan, entries)
    }

    /// Pairs every planned task with one disjoint execution input.
    ///
    /// # Errors
    ///
    /// Returns an error when the input identities differ from the
    /// plan or any two tasks share an artifact root.
    #[inline]
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "captured construction delegates topology sealing once"
        )
    )]
    fn new(
        after_tree: ObjectId,
        plan: CoveragePlan,
        entries: Vec<(TaskId, Context, TargetSpan)>,
    ) -> Result<Self, Error> {
        let expected = plan.plan().tasks();
        if entries.len() != expected.len() {
            return Err(Error::InvalidTopology {
                detail: "the execution inputs do not match the coverage plan",
            });
        }
        let inputs: BTreeMap<TaskId, (Context, TargetSpan)> = entries
            .into_iter()
            .map(|(task, context, target)| (task, (context, target)))
            .collect();
        if inputs.len() != expected.len()
            || !expected.iter().all(|task| inputs.contains_key(task.id()))
        {
            return Err(Error::InvalidTopology {
                detail: "the execution inputs do not match the coverage plan",
            });
        }
        let contexts: Vec<&Context> = inputs.values().map(|(context, _target)| context).collect();
        for (index, context) in contexts.iter().enumerate() {
            if contexts
                .iter()
                .skip(index.wrapping_add(1))
                .any(|other| !context.is_disjoint_from(other))
            {
                return Err(Error::InvalidTopology {
                    detail: "two coverage tasks share an artifact root",
                });
            }
        }
        Ok(Self {
            after_tree,
            plan,
            inputs,
        })
    }

    /// The exact captured after tree every target span names.
    #[inline]
    #[must_use]
    pub(crate) const fn after_tree(&self) -> ObjectId {
        self.after_tree
    }

    /// The sole sealed coverage plan for this execution.
    #[inline]
    #[must_use]
    pub(crate) const fn plan(&self) -> &CoveragePlan {
        &self.plan
    }

    /// One planned task's exact isolated input.
    #[inline]
    #[must_use]
    pub(crate) fn input(&self, id: &TaskId) -> Option<&(Context, TargetSpan)> {
        self.inputs.get(id)
    }
}

/// Appends one validated relative rendering to a validated absolute
/// root without consulting mutable filesystem state.
fn input_path(root: &AbsolutePath, suffix: &str) -> Result<AbsolutePath, Error> {
    let path = format!("{root}/{suffix}");
    AbsolutePath::parse(&path).map_err(|source| Error::InputPath {
        path,
        detail: source.to_string(),
    })
}

impl From<process::Error> for Error {
    #[inline]
    fn from(source: process::Error) -> Self {
        Self::Child { source }
    }
}

impl From<selection::Error> for Error {
    #[inline]
    fn from(source: selection::Error) -> Self {
        Self::Selection { source }
    }
}

/// One coverage task's validated execution topology.
///
/// The task root is the sole artifact-path determinant. Its target and
/// report directories are distinct named children, so callers cannot
/// construct equal or nested artifact paths by assigning fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// The workspace directory the run is invoked from.
    workspace: PathBuf,
    /// The invocation-owned root for this task and no other.
    task_root: PathBuf,
    /// The invocation-owned lockfile shared by every coverage task.
    lockfile: PathBuf,
    /// The effective Cargo axes this coverage task must reproduce.
    configuration: BuildConfiguration,
}

impl Context {
    /// Builds one context whose artifact root is disjoint from the
    /// repository.
    ///
    /// # Errors
    ///
    /// Returns an error when the workspace and task root are equal or
    /// nested in either direction.
    #[inline]
    pub fn new(
        workspace: &AbsolutePath,
        task_root: &AbsolutePath,
        lockfile: &Path,
        configuration: &BuildConfiguration,
    ) -> Result<Self, Error> {
        let overlap = if workspace == task_root {
            Some("the workspace and task root are equal")
        } else if task_root.starts_with(workspace) {
            Some("the task root lies inside the repository")
        } else if workspace.starts_with(task_root) {
            Some("the task root contains the repository")
        } else {
            None
        };
        if let Some(detail) = overlap {
            return Err(Error::InvalidTopology { detail });
        }
        Ok(Self {
            workspace: PathBuf::from(workspace.to_string()),
            task_root: PathBuf::from(task_root.to_string()),
            lockfile: lockfile.to_path_buf(),
            configuration: configuration.clone(),
        })
    }

    /// The task-owned Cargo target directory, where raw profiles live.
    #[inline]
    #[must_use]
    pub fn target_directory(&self) -> PathBuf {
        self.task_root.join(TARGET_DIRECTORY)
    }

    /// The task-owned report directory.
    #[inline]
    #[must_use]
    pub fn report_directory(&self) -> PathBuf {
        self.task_root.join(REPORT_DIRECTORY)
    }

    /// The export path this task writes.
    #[inline]
    #[must_use]
    pub fn report_path(&self) -> PathBuf {
        self.report_directory().join(REPORT_FILE)
    }

    /// The invocation-owned nextest configuration shared by every mode.
    #[inline]
    #[must_use]
    fn nextest_configuration(&self) -> PathBuf {
        self.lockfile.with_file_name(nextest::CONFIGURATION_FILE)
    }

    /// The environment every child receives: its own target directory
    /// and the pinned branch-coverage toolchain.
    #[inline]
    #[must_use]
    pub fn environment(&self) -> Vec<(String, String)> {
        let mut environment = cargo_environment(&self.target_directory(), &self.lockfile);
        environment.push((TOOLCHAIN_VARIABLE.to_owned(), BRANCH_TOOLCHAIN.to_owned()));
        environment
    }

    /// Whether this task's owned paths are disjoint from another's.
    #[inline]
    #[must_use]
    pub fn is_disjoint_from(&self, other: &Self) -> bool {
        !self.task_root.starts_with(&other.task_root)
            && !other.task_root.starts_with(&self.task_root)
    }

    /// Creates both artifact directories before a child receives them.
    fn prepare(&self) -> Result<(), Error> {
        for directory in [self.target_directory(), self.report_directory()] {
            fs::create_dir_all(&directory).map_err(|source| Error::Directory {
                directory,
                detail: source.to_string(),
            })?;
        }
        Ok(())
    }
}

/// The argument vector that runs one class's coverage.
#[inline]
#[must_use]
pub fn run_arguments(
    package: &PackageName,
    filterset: &str,
    report: &Path,
    configuration: &BuildConfiguration,
    nextest_configuration: &Path,
) -> Vec<String> {
    vec![
        "llvm-cov".to_owned(),
        "--locked".to_owned(),
        "--package".to_owned(),
        package.to_string(),
        "--target".to_owned(),
        configuration.target.text().to_owned(),
        "--no-cfg-coverage".to_owned(),
        "--no-cfg-coverage-nightly".to_owned(),
        "--branch".to_owned(),
        "--json".to_owned(),
        "--output-path".to_owned(),
        report.to_string_lossy().into_owned(),
        "nextest".to_owned(),
        "--cargo-profile".to_owned(),
        configuration.profile.name().to_owned(),
        "--config-file".to_owned(),
        nextest_configuration.to_string_lossy().into_owned(),
        IGNORE_DEFAULT_FILTER.to_owned(),
        "--no-fail-fast".to_owned(),
        "-E".to_owned(),
        filterset.to_owned(),
    ]
}

/// The exact tests one coverage task runs, which is one class and
/// never both.
///
/// # Errors
///
/// Returns an error when the task is not a coverage task.
#[inline]
pub fn class_tests(task: &Task) -> Result<Vec<&TestId>, Error> {
    match task.scope() {
        TaskScope::CoverageUnit { unit } => Ok(unit.tests().collect()),
        TaskScope::CoverageProperty { property } => Ok(property.tests().collect()),
        TaskScope::TestUnit { .. }
        | TaskScope::TestUnitAndProperty { .. }
        | TaskScope::MutationUnit { .. }
        | TaskScope::MutationProperty { .. } => Err(Error::ForeignScope {
            mode: task.mode().name(),
        }),
    }
}

/// Renders tests whose validated contract set already proves a
/// non-empty, single-package, safe-name selection.
#[expect(
    clippy::expect_used,
    clippy::single_call_fn,
    reason = "validated contract sets make the exact filterset projection infallible"
)]
fn exact_filterset(tests: &[&TestId]) -> String {
    render(tests).expect("validated contract sets project to one exact filterset")
}

/// One completed coverage run: the export the tool wrote, or the
/// cancellation that stopped it.
#[expect(
    clippy::exhaustive_enums,
    reason = "a coverage run either produced an export or was cancelled: a third case must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Run {
    /// The run finished and its export was read from the reported path.
    Exported {
        /// The exact child command that produced the export.
        command: String,
        /// The child's bounded output.
        observation: Observation,
        /// The path the export was written to.
        report: PathBuf,
        /// The export payload read from that path.
        export: String,
    },
    /// The run was cancelled before it started a child.
    Withheld {
        /// Why the run never produced a verdict.
        reason: Withheld,
    },
}

/// Runs one coverage task's class in complete isolation.
///
/// # Errors
///
/// Returns an error when the task is not a coverage task, the
/// selection cannot be projected, a child cannot run, or the run
/// exits without writing an export.
#[inline]
pub fn execute_task(
    executor: &dyn Executor,
    context: &Context,
    task: &Task,
    cancellation: &Cancellation,
) -> Result<Run, Error> {
    run_with(executor, context, task, cancellation, execute_cancellable)
}

/// Runs one coverage task through an explicit cancellable child boundary.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the public coverage operation is the sole production caller"
    )
)]
fn run_with<E>(
    executor: &E,
    context: &Context,
    task: &Task,
    cancellation: &Cancellation,
    execute: impl Fn(
        &E,
        &ChildRequest,
        &Cancellation,
    ) -> Result<ChildExecution<ChildResult, CancelledChild>, process::Error>,
) -> Result<Run, Error>
where
    E: Executor + ?Sized,
{
    let tests = class_tests(task)?;
    if cancellation.requested() {
        return Ok(Run::Withheld {
            reason: Withheld::Cancelled,
        });
    }
    let filterset = exact_filterset(&tests);
    context.prepare()?;
    let report = context.report_path();
    let request = ChildRequest {
        program: PROGRAM.to_owned(),
        arguments: run_arguments(
            &task.target().key().target.package,
            &filterset,
            &report,
            &context.configuration,
            &context.nextest_configuration(),
        ),
        directory: context.workspace.clone(),
        environment: context.environment(),
        stdout_capture: StdoutCapture::Diagnostic,
    };
    let command = request.rendered();
    finish_run(command, report, execute(executor, &request, cancellation))
}

/// Projects one attempted cancellable child into its exact coverage run.
#[expect(
    clippy::single_call_fn,
    reason = "the non-generic completion seam unifies production and injected cancellation evidence"
)]
fn finish_run(
    command: String,
    report: PathBuf,
    execution: Result<ChildExecution<ChildResult, CancelledChild>, process::Error>,
) -> Result<Run, Error> {
    let ChildExecution::Completed(result) = execution? else {
        return Ok(Run::Withheld {
            reason: Withheld::Cancelled,
        });
    };
    match result.completion {
        Completion::Succeeded => match fs::read_to_string(&report) {
            Ok(export) => Ok(Run::Exported {
                command,
                observation: result.observation,
                report,
                export,
            }),
            Err(source) => Err(Error::Report {
                command,
                report,
                detail: source.to_string(),
                observation: Box::new(result.observation),
            }),
        },
        Completion::Failed { exit } => Err(Error::RunFailed {
            command,
            exit,
            observation: Box::new(result.observation),
        }),
    }
}

/// Runs one planned coverage task through one sealed coverage plan.
///
/// # Errors
///
/// Returns an error when execution refuses or when the successful
/// child's export cannot produce a trustworthy source-level verdict.
#[inline]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the sealed coverage runner is the sole caller"
    )
)]
pub(crate) fn verified_run(
    executor: &dyn Executor,
    context: &Context,
    plan: &CoveragePlan,
    task: &Task,
    target: &TargetSpan,
    cancellation: &Cancellation,
) -> Result<TaskResult, Error> {
    let Run::Exported {
        command,
        observation,
        report,
        export: document,
    } = execute_task(executor, context, task, cancellation)?
    else {
        return Ok(TaskResult::Withheld {
            reason: Withheld::Cancelled,
        });
    };
    let export = coverage_model::parse(&document).map_err(|source| Error::Coverage {
        source,
        observation: Box::new(observation.clone()),
    })?;
    let analysis =
        coverage_model::analyze(plan.capability(), &export, target).map_err(|source| {
            Error::Coverage {
                source,
                observation: Box::new(observation.clone()),
            }
        })?;
    let claim = coverage_model::claim(plan.capability(), &analysis);
    let summary = coverage_model::report(plan.capability(), &analysis);
    let state = coverage_model::judge(
        plan.capability(),
        &analysis,
        observation.with_coverage_claim(claim),
    );
    Ok(TaskResult::Observed {
        command,
        report,
        state: Box::new(state),
        summary,
    })
}

#[cfg(test)]
/// Coverage-adapter tests: the pinned toolchain, the isolated paths,
/// and the one-class selection, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use super::{
        BRANCH_TOOLCHAIN, Context, CoverageExecution, IGNORE_DEFAULT_FILTER, PROGRAM,
        TOOLCHAIN_VARIABLE, run_arguments,
    };
    use crate::coverage::TargetSpan;
    use crate::model::contract::{
        BinaryKind, ContractPrefix, ContractSet, Property, RunnerBinaryId, TestBinaryId, TestId,
        TestName, Unit,
    };
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier, ModulePath,
        Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::{
        AbsolutePath, BuildConfiguration, FeatureSelection, ObjectId, Profile, RepositoryPath,
        TargetTriple,
    };
    use crate::model::repository::{ToolName, ToolProbe, ToolVersions, Version};
    use crate::model::task::{Capture, JobLimit, Observation, Task, TaskScope};
    use crate::plan::{CoveragePlan, plan_coverage};
    use crate::process::{
        CancellableChildExecution, Cancellation, ChildRequest, ChildResult, Completion,
        Error as ProcessError, Executor, StdoutCapture, default_execute_cancellable,
    };
    use core::cell::RefCell;
    use core::fmt as core_fmt;
    use core::num::NonZeroUsize;
    use core::slice::from_ref;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// A normalized absolute path fixture.
    fn absolute(path: impl AsRef<Path>) -> AbsolutePath {
        AbsolutePath::parse(&path.as_ref().to_string_lossy()).expect("the absolute path must parse")
    }

    /// The fixed effective Cargo axes used by adapter fixtures.
    fn configuration() -> BuildConfiguration {
        BuildConfiguration {
            target: TargetTriple::parse("x86_64-unknown-linux-gnu").expect("the target must parse"),
            profile: Profile::Test,
            features: FeatureSelection::Default,
        }
    }

    /// A context rooted at the given owned directory.
    pub(in crate::adapters::coverage) fn context(owned: impl Into<PathBuf>) -> Context {
        Context::new(
            &absolute("/workspace"),
            &absolute(owned.into()),
            Path::new("/owned/Cargo.lock"),
            &configuration(),
        )
        .expect("the coverage context must build")
    }

    /// A valid execution sealed over the requested captured tree.
    pub(in crate::adapters::coverage) fn coverage_execution(
        after_tree: ObjectId,
    ) -> CoverageExecution {
        coverage_execution_with_plan(after_tree, plan())
    }

    /// A valid execution sealed over the requested captured tree and plan.
    pub(in crate::adapters::coverage) fn coverage_execution_with_plan(
        after_tree: ObjectId,
        plan: CoveragePlan,
    ) -> CoverageExecution {
        let entries = plan
            .plan()
            .tasks()
            .iter()
            .zip(["/owned/property", "/owned/unit"])
            .map(|(task, root)| {
                let target = TargetSpan::of(
                    absolute("/workspace/src/lib.rs"),
                    &"x".repeat(32),
                    task.target().id().span,
                )
                .expect("the target span must build");
                (task.id().clone(), context(root), target)
            })
            .collect();
        CoverageExecution::new(after_tree, plan, entries)
            .expect("the coverage execution must build")
    }

    pub(super) mod context {
        /// The `new` contract.
        mod new {
            use super::super::super::Error;
            use super::super::Context;
            use super::super::{absolute, configuration};
            use std::path::{Path, PathBuf};

            #[test]
            fn derives_sibling_artifacts_from_one_valid_task_root() {
                let workspace = PathBuf::from("/workspace");
                let task_root = PathBuf::from("/owned/task");

                let context = Context::new(
                    &absolute(workspace),
                    &absolute(&task_root),
                    Path::new("/owned/Cargo.lock"),
                    &configuration(),
                )
                .expect("the disjoint context must build");
                let expected = (
                    task_root.join("target"),
                    task_root.join("report"),
                    task_root.join("report/coverage.json"),
                );
                let actual = (
                    context.target_directory(),
                    context.report_directory(),
                    context.report_path(),
                );

                assert_eq!(actual, expected);
            }

            #[test]
            fn refuses_an_equal_workspace_and_task_root() {
                let workspace = PathBuf::from("/workspace");
                let task_root = workspace.clone();
                let expected = Error::InvalidTopology {
                    detail: "the workspace and task root are equal",
                };

                let error = Context::new(
                    &absolute(workspace),
                    &absolute(task_root),
                    Path::new("/owned/Cargo.lock"),
                    &configuration(),
                )
                .expect_err("equal repository and artifact roots must be refused");

                assert_eq!(error, expected);
            }

            #[test]
            fn refuses_a_repository_internal_task_root() {
                let workspace = PathBuf::from("/workspace");
                let task_root = workspace.join(".rust-test-isolator/task");
                let expected = Error::InvalidTopology {
                    detail: "the task root lies inside the repository",
                };

                let error = Context::new(
                    &absolute(workspace),
                    &absolute(task_root),
                    Path::new("/owned/Cargo.lock"),
                    &configuration(),
                )
                .expect_err("a repository-internal task root must be refused");

                assert_eq!(error, expected);
            }

            #[test]
            fn refuses_a_task_root_containing_the_repository() {
                let task_root = PathBuf::from("/owned");
                let workspace = task_root.join("repository");
                let expected = Error::InvalidTopology {
                    detail: "the task root contains the repository",
                };

                let error = Context::new(
                    &absolute(workspace),
                    &absolute(task_root),
                    Path::new("/owned/Cargo.lock"),
                    &configuration(),
                )
                .expect_err("a task root containing the repository must be refused");

                assert_eq!(error, expected);
            }
        }

        /// The `environment` contract.
        mod environment {
            use super::super::{BRANCH_TOOLCHAIN, TOOLCHAIN_VARIABLE, context};

            #[test]
            fn returns_task_owned_cargo_paths_and_the_pinned_toolchain() {
                let context = context("/owned/task");

                let environment = context.environment();
                let expected = vec![
                    (
                        "CARGO_TARGET_DIR".to_owned(),
                        "/owned/task/target".to_owned(),
                    ),
                    (
                        "CARGO_BUILD_BUILD_DIR".to_owned(),
                        "/owned/task/target".to_owned(),
                    ),
                    (
                        "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
                        "/owned/Cargo.lock".to_owned(),
                    ),
                    (TOOLCHAIN_VARIABLE.to_owned(), BRANCH_TOOLCHAIN.to_owned()),
                ];

                assert_eq!(environment, expected);
            }
        }

        /// The `report_directory` contract.
        mod report_directory {
            use super::super::context;
            use std::path::PathBuf;

            #[test]
            fn returns_the_task_owned_report_directory() {
                let context = context("/owned/task");

                let directory = context.report_directory();
                let expected = PathBuf::from("/owned/task/report");

                assert_eq!(directory, expected);
            }
        }

        /// The `report_path` contract.
        mod report_path {
            use super::super::context;
            use std::path::PathBuf;

            #[test]
            fn returns_the_task_owned_coverage_export_path() {
                let context = context("/owned/task");

                let path = context.report_path();
                let expected = PathBuf::from("/owned/task/report/coverage.json");

                assert_eq!(path, expected);
            }
        }

        /// The `target_directory` contract.
        mod target_directory {
            use super::super::context;
            use std::path::PathBuf;

            #[test]
            fn returns_the_task_owned_cargo_target_directory() {
                let context = context("/owned/task");

                let directory = context.target_directory();
                let expected = PathBuf::from("/owned/task/target");

                assert_eq!(directory, expected);
            }
        }

        mod is_disjoint_from {
            use super::super::context;

            #[test]
            fn accepts_two_tasks_with_separate_owned_roots() {
                let unit = context("/owned/unit");
                let property = context("/owned/property");

                let disjoint = unit.is_disjoint_from(&property);

                assert!(disjoint, "two class tasks must share no artifact state");
            }

            #[test]
            fn refuses_two_tasks_sharing_one_owned_root() {
                let unit = context("/owned/shared");
                let property = context("/owned/shared");

                let disjoint = unit.is_disjoint_from(&property);

                assert!(!disjoint, "a shared root would merge two profiles");
            }

            #[test]
            fn refuses_two_tasks_with_nested_owned_roots() {
                let unit = context("/owned/unit");
                let property = context("/owned/unit/property");

                let disjoint = unit.is_disjoint_from(&property);

                assert!(!disjoint, "a nested root would share profile state");
            }
        }
    }

    pub(super) mod error {
        pub(in super::super) mod from {
            /// The `process::Error` trait argument.
            mod process {
                /// The `process::Error` type path.
                mod error {
                    /// The `From<process::Error>::from` contract.
                    use super::super::super::super::super::Error;
                    use crate::process::Error as ProcessError;

                    #[test]
                    fn retains_the_typed_source() {
                        let source = ProcessError::Spawn {
                            command: "cargo llvm-cov".to_owned(),
                            detail: "injected".to_owned(),
                        };

                        let error = Error::from(source.clone());
                        let expected = Error::Child { source };

                        assert_eq!(error, expected);
                    }
                }
            }

            /// The `selection::Error` trait argument.
            mod selection {
                /// The `selection::Error` type path.
                mod error {
                    /// The `From<selection::Error>::from` contract.
                    use super::super::super::super::super::Error;
                    use crate::contracts::selection;

                    #[test]
                    fn retains_the_typed_source() {
                        let source = selection::Error::Projection {
                            missing: vec!["alpha::tests::unit".to_owned()],
                            extra: vec!["alpha::tests::foreign".to_owned()],
                        };

                        let error = Error::from(source.clone());
                        let expected = Error::Selection { source };

                        assert_eq!(error, expected);
                    }
                }
            }
        }

        pub(in crate::adapters::coverage) mod into_child_result {
            use super::super::super::Error;
            use super::super::observation;
            use crate::coverage::Error as CoverageError;
            use crate::model::task::FailedExit;
            use crate::process::{ChildResult, Completion};
            use core::num::NonZeroU8;
            use std::path::PathBuf;

            /// Exercises every completion-transfer branch in the requested order.
            pub(in crate::adapters::coverage) fn scenario_matrix(reverse: bool) -> usize {
                let exit = FailedExit::Code {
                    code: NonZeroU8::MIN,
                };
                let succeeded = Some(ChildResult {
                    completion: Completion::Succeeded,
                    observation: observation(),
                });
                let mut scenarios = vec![
                    (
                        Error::Coverage {
                            source: CoverageError::ExecutionCountOverflow,
                            observation: Box::new(observation()),
                        },
                        succeeded.clone(),
                    ),
                    (
                        Error::Report {
                            command: "cargo llvm-cov".to_owned(),
                            report: PathBuf::from("/owned/report/coverage.json"),
                            detail: "missing report".to_owned(),
                            observation: Box::new(observation()),
                        },
                        succeeded,
                    ),
                    (
                        Error::RunFailed {
                            command: "cargo llvm-cov".to_owned(),
                            exit,
                            observation: Box::new(observation()),
                        },
                        Some(ChildResult {
                            completion: Completion::Failed { exit },
                            observation: observation(),
                        }),
                    ),
                    (Error::ForeignScope { mode: "test" }, None),
                ];
                if reverse {
                    scenarios.reverse();
                }
                let count = scenarios.len();
                for (error, expected) in scenarios {
                    assert_eq!(error.into_child_result(), expected);
                }
                count
            }

            #[test]
            fn preserves_every_completion_scenario() {
                assert_eq!(scenario_matrix(false), 4);
            }

            #[test]
            fn preserves_a_failed_completion_and_observation() {
                let exit = FailedExit::Code {
                    code: NonZeroU8::MIN,
                };
                let error = Error::RunFailed {
                    command: "cargo llvm-cov".to_owned(),
                    exit,
                    observation: Box::new(observation()),
                };
                let expected = Some(ChildResult {
                    completion: Completion::Failed { exit },
                    observation: observation(),
                });

                let result = error.into_child_result();

                assert_eq!(result, expected);
            }

            #[test]
            fn preserves_a_successful_completion_and_observation() {
                let error = Error::Report {
                    command: "cargo llvm-cov".to_owned(),
                    report: PathBuf::from("/owned/report/coverage.json"),
                    detail: "missing report".to_owned(),
                    observation: Box::new(observation()),
                };
                let expected = Some(ChildResult {
                    completion: Completion::Succeeded,
                    observation: observation(),
                });

                let result = error.into_child_result();

                assert_eq!(result, expected);
            }

            #[test]
            fn refuses_an_error_raised_before_child_completion() {
                let error = Error::ForeignScope { mode: "test" };

                let result = error.into_child_result();

                assert_eq!(result, None);
            }
        }

        pub(in super::super) mod fmt {
            pub(in super::super::super) mod display {
                pub(in crate::adapters::coverage) mod fmt {
                    use super::super::super::super::super::Error;
                    use super::super::super::super::observation;
                    use crate::contracts::selection;
                    use crate::coverage::Error as CoverageError;
                    use crate::git::blob;
                    use crate::model::repository::RepositoryPath;
                    use crate::model::task::FailedExit;
                    use crate::process::Error as ProcessError;
                    use core::num::NonZeroU8;
                    use std::path::PathBuf;

                    /// Exercises every formatting branch in the requested order.
                    #[expect(
                        clippy::too_many_lines,
                        reason = "one exhaustive matrix keeps all error variants in a reviewable contract"
                    )]
                    pub(in crate::adapters::coverage) fn scenario_matrix(reverse: bool) -> usize {
                        let process = ProcessError::Spawn {
                            command: "cargo llvm-cov".to_owned(),
                            detail: "unavailable".to_owned(),
                        };
                        let process_rendered = process.to_string();
                        let selection = selection::Error::EmptySelection;
                        let selection_rendered = selection.to_string();
                        let path =
                            RepositoryPath::parse("src/lib.rs").expect("the path must parse");
                        let source_read =
                            blob::Error::ListingEvidenceWithoutBlob { path: path.clone() };
                        let source_read_rendered = source_read.to_string();
                        let coverage = CoverageError::ExecutionCountOverflow;
                        let coverage_rendered = coverage.to_string();
                        let target_span = CoverageError::Span {
                            file: "/workspace/src/lib.rs".to_owned(),
                            start: 0,
                            end: 2,
                        };
                        let target_span_rendered = target_span.to_string();
                        let mut scenarios = vec![
                            (Error::Child { source: process }, process_rendered),
                            (Error::Selection { source: selection }, selection_rendered),
                            (
                                Error::InvalidTopology {
                                    detail: "the roots overlap",
                                },
                                "the coverage context has invalid topology: the roots overlap".to_owned(),
                            ),
                            (
                                Error::CapturedSource { path },
                                "the captured after tree has no UTF-8 source for coverage target src/lib.rs"
                                    .to_owned(),
                            ),
                            (
                                Error::CapturedSourceRead {
                                    source: source_read,
                                },
                                source_read_rendered,
                            ),
                            (
                                Error::InputPath {
                                    path: "/workspace/..".to_owned(),
                                    detail: "noncanonical".to_owned(),
                                },
                                "coverage input path /workspace/.. is unusable: noncanonical".to_owned(),
                            ),
                            (
                                Error::TargetSpan {
                                    source: target_span,
                                },
                                target_span_rendered,
                            ),
                            (
                                Error::Directory {
                                    directory: PathBuf::from("/owned/target"),
                                    detail: "unavailable".to_owned(),
                                },
                                "the coverage directory /owned/target could not be created: unavailable"
                                    .to_owned(),
                            ),
                            (
                                Error::RunFailed {
                                    command: "cargo llvm-cov".to_owned(),
                                    exit: FailedExit::Code {
                                        code: NonZeroU8::MIN,
                                    },
                                    observation: Box::new(observation()),
                                },
                                "cargo llvm-cov exited with exit code 1 without producing a coverage export: \
                                 coverage stderr\n"
                                    .to_owned(),
                            ),
                            (
                                Error::Coverage {
                                    source: coverage,
                                    observation: Box::new(observation()),
                                },
                                coverage_rendered,
                            ),
                            (
                                Error::Report {
                                    command: "cargo llvm-cov".to_owned(),
                                    report: PathBuf::from("/owned/report/coverage.json"),
                                    detail: "missing report".to_owned(),
                                    observation: Box::new(observation()),
                                },
                                "cargo llvm-cov reported success but its export \
                                 /owned/report/coverage.json could not be read: missing report"
                                    .to_owned(),
                            ),
                            (
                                Error::ForeignScope { mode: "test" },
                                "the coverage adapter cannot run a test task".to_owned(),
                            ),
                        ];
                        if reverse {
                            scenarios.reverse();
                        }
                        let count = scenarios.len();
                        for (error, expected) in scenarios {
                            assert_eq!(error.to_string(), expected);
                        }
                        count
                    }

                    #[test]
                    fn renders_every_refusal() {
                        assert_eq!(scenario_matrix(false), 12);
                    }

                    #[test]
                    fn renders_a_failed_child_with_its_exact_exit_and_diagnostic() {
                        let error = Error::RunFailed {
                            command: "cargo llvm-cov".to_owned(),
                            exit: FailedExit::Code {
                                code: NonZeroU8::MIN,
                            },
                            observation: Box::new(observation()),
                        };

                        let rendered = error.to_string();

                        assert_eq!(
                            rendered,
                            "cargo llvm-cov exited with exit code 1 without producing a coverage export: \
                             coverage stderr\n"
                        );
                    }

                    #[test]
                    fn renders_a_missing_report_with_its_exact_path_and_diagnostic() {
                        let error = Error::Report {
                            command: "cargo llvm-cov".to_owned(),
                            report: PathBuf::from("/owned/report/coverage.json"),
                            detail: "missing report".to_owned(),
                            observation: Box::new(observation()),
                        };

                        let rendered = error.to_string();

                        assert_eq!(
                            rendered,
                            "cargo llvm-cov reported success but its export \
                             /owned/report/coverage.json could not be read: missing report"
                        );
                    }

                    #[test]
                    fn renders_missing_captured_source() {
                        let error = Error::CapturedSource {
                            path: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                        };

                        let rendered = error.to_string();

                        assert_eq!(
                            rendered,
                            "the captured after tree has no UTF-8 source for coverage target src/lib.rs"
                        );
                    }

                    #[test]
                    fn renders_an_unusable_input_path() {
                        let error = Error::InputPath {
                            path: "/workspace/..".to_owned(),
                            detail: "noncanonical".to_owned(),
                        };

                        let rendered = error.to_string();

                        assert_eq!(
                            rendered,
                            "coverage input path /workspace/.. is unusable: noncanonical"
                        );
                    }

                    #[test]
                    fn renders_an_invalid_target_span() {
                        let error = Error::TargetSpan {
                            source: CoverageError::Span {
                                file: "/workspace/src/lib.rs".to_owned(),
                                start: 0,
                                end: 2,
                            },
                        };

                        let rendered = error.to_string();

                        assert_eq!(
                            rendered,
                            "the owned span 0..2 does not address the current /workspace/src/lib.rs"
                        );
                    }
                }
            }
        }

        pub(in crate::adapters::coverage) mod class {
            use super::super::super::Error;
            use super::super::observation;
            use crate::contracts::selection;
            use crate::coverage::Error as CoverageError;
            use crate::failure::FailureClass;
            use crate::git::blob;
            use crate::model::repository::RepositoryPath;
            use crate::model::task::FailedExit;
            use crate::process::Error as ProcessError;
            use core::num::NonZeroU8;
            use std::path::PathBuf;

            /// Exercises every classification branch in the requested order.
            pub(in crate::adapters::coverage) fn scenario_matrix(reverse: bool) -> usize {
                let path = RepositoryPath::parse("src/lib.rs").expect("the path must parse");
                let mut scenarios = vec![
                    (
                        Error::Child {
                            source: ProcessError::Spawn {
                                command: "cargo llvm-cov".to_owned(),
                                detail: "unavailable".to_owned(),
                            },
                        },
                        FailureClass::Tooling,
                    ),
                    (
                        Error::Selection {
                            source: selection::Error::EmptySelection,
                        },
                        FailureClass::Contract,
                    ),
                    (
                        Error::InvalidTopology {
                            detail: "the roots overlap",
                        },
                        FailureClass::Internal,
                    ),
                    (
                        Error::CapturedSource { path: path.clone() },
                        FailureClass::Repository,
                    ),
                    (
                        Error::CapturedSourceRead {
                            source: blob::Error::ListingEvidenceWithoutBlob { path },
                        },
                        FailureClass::Internal,
                    ),
                    (
                        Error::InputPath {
                            path: "/workspace/..".to_owned(),
                            detail: "noncanonical".to_owned(),
                        },
                        FailureClass::Internal,
                    ),
                    (
                        Error::TargetSpan {
                            source: CoverageError::Span {
                                file: "/workspace/src/lib.rs".to_owned(),
                                start: 0,
                                end: 2,
                            },
                        },
                        FailureClass::Repository,
                    ),
                    (
                        Error::Directory {
                            directory: PathBuf::from("/owned/target"),
                            detail: "unavailable".to_owned(),
                        },
                        FailureClass::Tooling,
                    ),
                    (
                        Error::RunFailed {
                            command: "cargo llvm-cov".to_owned(),
                            exit: FailedExit::Code {
                                code: NonZeroU8::MIN,
                            },
                            observation: Box::new(observation()),
                        },
                        FailureClass::Tooling,
                    ),
                    (
                        Error::Coverage {
                            source: CoverageError::ExecutionCountOverflow,
                            observation: Box::new(observation()),
                        },
                        FailureClass::Tooling,
                    ),
                    (
                        Error::Report {
                            command: "cargo llvm-cov".to_owned(),
                            report: PathBuf::from("/owned/report/coverage.json"),
                            detail: "missing report".to_owned(),
                            observation: Box::new(observation()),
                        },
                        FailureClass::Tooling,
                    ),
                    (Error::ForeignScope { mode: "test" }, FailureClass::Internal),
                ];
                if reverse {
                    scenarios.reverse();
                }
                let count = scenarios.len();
                for (error, expected) in scenarios {
                    assert_eq!(error.class(), expected);
                }
                count
            }

            #[test]
            fn classifies_every_refusal() {
                assert_eq!(scenario_matrix(false), 12);
            }

            #[test]
            fn classifies_a_target_span_as_repository() {
                let error = Error::TargetSpan {
                    source: CoverageError::Span {
                        file: "/workspace/src/lib.rs".to_owned(),
                        start: 0,
                        end: 2,
                    },
                };

                let class = error.class();

                assert_eq!(class, FailureClass::Repository);
            }

            #[test]
            fn classifies_an_input_path_as_internal() {
                let error = Error::InputPath {
                    path: "/workspace/..".to_owned(),
                    detail: "noncanonical".to_owned(),
                };

                let class = error.class();

                assert_eq!(class, FailureClass::Internal);
            }
        }

        #[expect(
            clippy::module_inception,
            reason = "the contract path mirrors the exact Rust source identity"
        )]
        pub(in super::super) mod error {
            #[expect(
                clippy::module_inception,
                reason = "the contract path mirrors the exact Rust source identity"
            )]
            pub(in super::super::super) mod error {
                pub(in crate::adapters::coverage) mod source {
                    use super::super::super::super::super::Error;
                    use super::super::super::super::observation;
                    use crate::contracts::selection;
                    use crate::coverage::Error as CoverageError;
                    use crate::git::blob;
                    use crate::model::repository::RepositoryPath;
                    use crate::model::task::FailedExit;
                    use crate::process::Error as ProcessError;
                    use core::error::Error as _;
                    use core::num::NonZeroU8;
                    use std::path::PathBuf;

                    /// Exercises every source-presence branch in the requested order.
                    pub(in crate::adapters::coverage) fn scenario_matrix(reverse: bool) -> usize {
                        let path =
                            RepositoryPath::parse("src/lib.rs").expect("the path must parse");
                        let mut scenarios = vec![
                            (
                                Error::Child {
                                    source: ProcessError::Spawn {
                                        command: "cargo llvm-cov".to_owned(),
                                        detail: "unavailable".to_owned(),
                                    },
                                },
                                true,
                            ),
                            (
                                Error::Selection {
                                    source: selection::Error::EmptySelection,
                                },
                                true,
                            ),
                            (
                                Error::CapturedSourceRead {
                                    source: blob::Error::ListingEvidenceWithoutBlob {
                                        path: path.clone(),
                                    },
                                },
                                true,
                            ),
                            (
                                Error::Coverage {
                                    source: CoverageError::ExecutionCountOverflow,
                                    observation: Box::new(observation()),
                                },
                                true,
                            ),
                            (
                                Error::TargetSpan {
                                    source: CoverageError::Span {
                                        file: "/workspace/src/lib.rs".to_owned(),
                                        start: 0,
                                        end: 2,
                                    },
                                },
                                true,
                            ),
                            (Error::CapturedSource { path }, false),
                            (
                                Error::Directory {
                                    directory: PathBuf::from("/owned/target"),
                                    detail: "unavailable".to_owned(),
                                },
                                false,
                            ),
                            (Error::ForeignScope { mode: "test" }, false),
                            (
                                Error::InputPath {
                                    path: "/workspace/..".to_owned(),
                                    detail: "noncanonical".to_owned(),
                                },
                                false,
                            ),
                            (
                                Error::InvalidTopology {
                                    detail: "the roots overlap",
                                },
                                false,
                            ),
                            (
                                Error::Report {
                                    command: "cargo llvm-cov".to_owned(),
                                    report: PathBuf::from("/owned/report/coverage.json"),
                                    detail: "missing report".to_owned(),
                                    observation: Box::new(observation()),
                                },
                                false,
                            ),
                            (
                                Error::RunFailed {
                                    command: "cargo llvm-cov".to_owned(),
                                    exit: FailedExit::Code {
                                        code: NonZeroU8::MIN,
                                    },
                                    observation: Box::new(observation()),
                                },
                                false,
                            ),
                        ];
                        if reverse {
                            scenarios.reverse();
                        }
                        let count = scenarios.len();
                        for (error, expected) in scenarios {
                            assert_eq!(error.source().is_some(), expected);
                        }
                        count
                    }

                    #[test]
                    fn exposes_only_nested_refusals() {
                        assert_eq!(scenario_matrix(false), 12);
                    }

                    #[test]
                    fn exposes_a_target_span_failure() {
                        let error = Error::TargetSpan {
                            source: CoverageError::Span {
                                file: "/workspace/src/lib.rs".to_owned(),
                                start: 0,
                                end: 2,
                            },
                        };

                        let source = error.source().map(ToString::to_string);

                        assert_eq!(
                            source,
                            Some(
                                "the owned span 0..2 does not address the current /workspace/src/lib.rs"
                                    .to_owned()
                            )
                        );
                    }

                    #[test]
                    fn exposes_a_coverage_failure() {
                        let error = Error::Coverage {
                            source: CoverageError::ExecutionCountOverflow,
                            observation: Box::new(observation()),
                        };

                        let source = error.source().map(ToString::to_string);

                        assert_eq!(
                            source,
                            Some("generated-function execution counts exceed u64::MAX".to_owned())
                        );
                    }
                }
            }
        }
    }

    /// The exact request expected for one class's selected test.
    fn expected_request(owned: &Context, test_name: &str) -> ChildRequest {
        ChildRequest {
            program: PROGRAM.to_owned(),
            arguments: vec![
                "llvm-cov".to_owned(),
                "--locked".to_owned(),
                "--package".to_owned(),
                "alpha".to_owned(),
                "--target".to_owned(),
                "x86_64-unknown-linux-gnu".to_owned(),
                "--no-cfg-coverage".to_owned(),
                "--no-cfg-coverage-nightly".to_owned(),
                "--branch".to_owned(),
                "--json".to_owned(),
                "--output-path".to_owned(),
                owned.report_path().to_string_lossy().into_owned(),
                "nextest".to_owned(),
                "--cargo-profile".to_owned(),
                "test".to_owned(),
                "--config-file".to_owned(),
                "/owned/rust-test-isolator-nextest.toml".to_owned(),
                IGNORE_DEFAULT_FILTER.to_owned(),
                "--no-fail-fast".to_owned(),
                "-E".to_owned(),
                format!("package(=alpha) & ((binary_id(=alpha) & test(={test_name})))"),
            ],
            directory: PathBuf::from("/workspace"),
            environment: vec![
                (
                    "CARGO_TARGET_DIR".to_owned(),
                    owned.target_directory().to_string_lossy().into_owned(),
                ),
                (
                    "CARGO_BUILD_BUILD_DIR".to_owned(),
                    owned.target_directory().to_string_lossy().into_owned(),
                ),
                (
                    "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
                    "/owned/Cargo.lock".to_owned(),
                ),
                (TOOLCHAIN_VARIABLE.to_owned(), BRANCH_TOOLCHAIN.to_owned()),
            ],
            stdout_capture: StdoutCapture::Diagnostic,
        }
    }

    /// An executor recording its requests and replaying one result.
    struct Fixed {
        /// The result every child reports.
        result: ChildResult,
        /// The export written before one successful result returns.
        export: Option<(PathBuf, String)>,
        /// Every request the adapter issued.
        requests: RefCell<Vec<ChildRequest>>,
    }

    impl core_fmt::Debug for Fixed {
        fn fmt(&self, f: &mut core_fmt::Formatter<'_>) -> core_fmt::Result {
            f.write_str("Fixed")
        }
    }

    impl Executor for Fixed {
        #[expect(
            clippy::unwrap_in_result,
            reason = "the fake executor must fail immediately when its arranged report cannot be written"
        )]
        fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
            self.requests.borrow_mut().push(request.clone());
            if let Some((report, export)) = &self.export {
                fs::write(report, export).expect("the fake coverage export must be writable");
            }
            Ok(self.result.clone())
        }

        #[inline]
        fn execute_cancellable(
            &self,
            request: &ChildRequest,
            cancellation: &Cancellation,
        ) -> Result<CancellableChildExecution, ProcessError> {
            default_execute_cancellable(self, request, cancellation)
        }
    }

    /// An executor that refuses before a child starts.
    #[derive(Debug)]
    struct Failing;

    impl Executor for Failing {
        fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
            Err(ProcessError::Spawn {
                command: request.rendered(),
                detail: "injected child refusal".to_owned(),
            })
        }

        #[inline]
        fn execute_cancellable(
            &self,
            request: &ChildRequest,
            cancellation: &Cancellation,
        ) -> Result<CancellableChildExecution, ProcessError> {
            default_execute_cancellable(self, request, cancellation)
        }
    }

    /// An executor injecting cancellation after one child was admitted.
    struct Cancelling {
        /// Every exact request admitted before cancellation.
        requests: RefCell<Vec<ChildRequest>>,
    }

    impl core_fmt::Debug for Cancelling {
        fn fmt(&self, f: &mut core_fmt::Formatter<'_>) -> core_fmt::Result {
            f.write_str("Cancelling")
        }
    }

    impl Executor for Cancelling {
        fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
            Err(ProcessError::Spawn {
                command: request.rendered(),
                detail: "the injected executor requires cancellation".to_owned(),
            })
        }

        #[inline]
        fn execute_cancellable(
            &self,
            request: &ChildRequest,
            cancellation: &Cancellation,
        ) -> Result<CancellableChildExecution, ProcessError> {
            default_execute_cancellable(self, request, cancellation)
        }
    }

    /// One bounded observation returned by the recording executor.
    fn observation() -> Observation {
        let stdout = "coverage stdout\n";
        let stderr = "coverage stderr\n";
        Observation::captured(
            Capture::new(
                stdout,
                stdout.len().try_into().expect("the length must fit"),
            )
            .expect("the stdout capture must build"),
            Capture::new(
                stderr,
                stderr.len().try_into().expect("the length must fit"),
            )
            .expect("the stderr capture must build"),
        )
    }

    /// A recording executor whose child writes the expected export.
    fn succeeding(owned: &Context, export: &str) -> Fixed {
        Fixed {
            result: ChildResult {
                completion: Completion::Succeeded,
                observation: observation(),
            },
            export: Some((owned.report_path(), export.to_owned())),
            requests: RefCell::new(Vec::new()),
        }
    }

    /// One test identity in the `alpha` package.
    fn test_id(name: &str) -> TestId {
        TestId {
            binary: TestBinaryId {
                package: PackageName::parse("alpha").expect("the package must parse"),
                target: TargetName::parse("alpha").expect("the target must parse"),
                kind: BinaryKind::Library,
                runner_id: RunnerBinaryId::parse("alpha").expect("the binary ID must parse"),
            },
            name: TestName::parse(name).expect("the name must parse"),
        }
    }

    /// One coverage task in the given class.
    pub(in crate::adapters::coverage) fn task(unit: bool) -> Task {
        task_for_class(unit, false)
    }

    /// One mutation task in the given class.
    pub(in crate::adapters::coverage) fn mutation_task(unit: bool) -> Task {
        task_for_class(unit, true)
    }

    /// One default-mode task with only units or with both contract classes.
    #[expect(
        clippy::unreachable,
        reason = "the focused fixture combines known coverage contract sets into a default scope"
    )]
    pub(in crate::adapters::coverage) fn test_task(with_property: bool) -> Task {
        let unit_task = task(true);
        let TaskScope::CoverageUnit { unit } = unit_task.scope() else {
            unreachable!("the fixture is a unit coverage task")
        };
        let scope = if with_property {
            let property_task = task(false);
            let TaskScope::CoverageProperty { property } = property_task.scope() else {
                unreachable!("the fixture is a property coverage task")
            };
            TaskScope::TestUnitAndProperty {
                unit: unit.clone(),
                property: property.clone(),
            }
        } else {
            TaskScope::TestUnit { unit: unit.clone() }
        };
        Task::new(unit_task.target().clone(), scope).expect("the default task must build")
    }

    /// One task in the requested class and mode.
    fn task_for_class(unit_class: bool, mutation: bool) -> Task {
        let key = FunctionKey {
            target: CargoTarget {
                package: PackageName::parse("alpha").expect("the package must parse"),
                name: TargetName::parse("alpha").expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner: Owner::Free,
            name: Identifier::parse("double").expect("the name must parse"),
        };
        let id = FunctionId {
            key: key.clone(),
            file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
            span: SourceRange::new(0, 32).expect("the span must build"),
        };
        let target = TargetFunction::new(
            id,
            Visibility::PublicContract,
            ExplicitInputs::Present,
            &CfgActivity::Active,
        )
        .expect("an active function must become a target");
        let contract = key.name.clone();
        let scope = if unit_class {
            let unit = ContractSet::<Unit>::new(
                key,
                ContractPrefix::new(ModulePath::default(), contract),
                vec![test_id("tests::double::doubles_two")],
            )
            .expect("the unit contract must build");
            if mutation {
                TaskScope::MutationUnit { unit }
            } else {
                TaskScope::CoverageUnit { unit }
            }
        } else {
            let property = ContractSet::<Property>::new(
                key,
                ContractPrefix::new(ModulePath::default(), contract),
                vec![test_id("proptests::double::holds")],
            )
            .expect("the property contract must build");
            if mutation {
                TaskScope::MutationProperty { property }
            } else {
                TaskScope::CoverageProperty { property }
            }
        };
        Task::new(target, scope).expect("the task must build")
    }

    /// One non-coverage task carrying a valid unit contract.
    #[expect(
        clippy::unreachable,
        reason = "the focused fixture converts its known unit-coverage scope into a mutation scope"
    )]
    fn foreign_task() -> Task {
        let coverage = task(true);
        let TaskScope::CoverageUnit { unit } = coverage.scope() else {
            unreachable!("the fixture is a unit coverage task")
        };
        Task::new(
            coverage.target().clone(),
            TaskScope::MutationUnit { unit: unit.clone() },
        )
        .expect("the mutation task must build")
    }

    mod boundary_contract {
        use super::super::Error;
        use super::observation;
        use crate::contracts::selection;
        use crate::failure::FailureClass;
        use crate::model::task::FailedExit;
        use crate::process::Error as ProcessError;
        use core::error::Error as _;
        use core::num::NonZeroU8;
        use std::path::PathBuf;

        #[test]
        fn errors_retain_their_classes_sources_and_renderings() {
            let errors = [
                Error::from(ProcessError::Spawn {
                    command: "cargo llvm-cov".to_owned(),
                    detail: "injected".to_owned(),
                }),
                Error::from(selection::Error::EmptySelection),
                Error::InvalidTopology { detail: "overlap" },
                Error::Directory {
                    directory: PathBuf::from("/owned/target"),
                    detail: "read only".to_owned(),
                },
                Error::RunFailed {
                    command: "cargo llvm-cov".to_owned(),
                    exit: FailedExit::Code {
                        code: NonZeroU8::MIN,
                    },
                    observation: Box::new(observation()),
                },
                Error::Report {
                    command: "cargo llvm-cov".to_owned(),
                    report: PathBuf::from("/owned/report/coverage.json"),
                    detail: "missing".to_owned(),
                    observation: Box::new(observation()),
                },
                Error::ForeignScope { mode: "test" },
            ];
            let classes = [
                FailureClass::Tooling,
                FailureClass::Contract,
                FailureClass::Internal,
                FailureClass::Tooling,
                FailureClass::Tooling,
                FailureClass::Tooling,
                FailureClass::Internal,
            ];

            for (position, (error, class)) in errors.into_iter().zip(classes).enumerate() {
                assert_eq!(error.class(), class);
                assert_eq!(error.source().is_some(), matches!(position, 0 | 1));
                assert!(!error.to_string().is_empty());
            }
        }
    }

    /// One exact coverage plan containing both tasks for the fixture target.
    fn plan() -> CoveragePlan {
        plan_with_jobs(NonZeroUsize::MIN)
    }

    /// One exact coverage plan with the requested outer concurrency.
    pub(in crate::adapters::coverage) fn plan_with_jobs(concurrency: NonZeroUsize) -> CoveragePlan {
        use crate::contracts::inventory::{SUPPORTED_RUNNER, parse};
        use crate::contracts::map::map_all;

        let target = task(true).target().clone();
        let runner = Version::parse(SUPPORTED_RUNNER).expect("the runner version must parse");
        let inventory = parse(
            r#"{"test-count":2,"rust-suites":{"alpha":{"package-name":"alpha",
            "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed",
            "testcases":{"tests::double::doubles_two":{"ignored":false,
            "filter-match":{"status":"matches"}},"proptests::double::holds":{"ignored":false,
            "filter-match":{"status":"matches"}}}}}}"#,
            &runner,
        )
        .expect("the inventory must parse");
        let contracts =
            map_all(from_ref(&target), &[], &inventory).expect("the target contracts must map");
        let versions = ToolVersions::from_probes(vec![
            ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                .expect("the Cargo probe must parse"),
            ToolProbe::parse(
                ToolName::CargoBranchCoverage,
                "cargo 1.100.0-nightly (b2e9d5f9d 2026-09-02)",
            )
            .expect("the branch Cargo probe must parse"),
            ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                .expect("the compiler probe must parse"),
            ToolProbe::parse(
                ToolName::CargoNextest,
                "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
            )
            .expect("the runner probe must parse"),
            ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.7")
                .expect("the coverage probe must parse"),
            ToolProbe::parse(
                ToolName::RustcBranchCoverage,
                "rustc 1.100.0-nightly (2e2b193f8 2026-09-02)",
            )
            .expect("the branch compiler probe must parse"),
        ])
        .expect("the tool table must build");
        let jobs = JobLimit::new(concurrency).expect("the job limit must be valid");

        plan_coverage(&[target], &contracts, &versions, jobs, false)
            .expect("the coverage plan must build")
    }

    /// The `run_arguments` contract.
    mod run_arguments {
        use super::{configuration, run_arguments};
        use crate::model::function::PackageName;
        use std::path::Path;

        #[test]
        fn selects_the_task_package_before_forwarding_the_exact_nextest_filter() {
            let arguments = run_arguments(
                &PackageName::parse("member").expect("package"),
                "package(=member) & test(=tests::member)",
                Path::new("/owned/report.json"),
                &configuration(),
                Path::new("/owned/nextest.toml"),
            );

            assert_eq!(
                arguments,
                [
                    "llvm-cov",
                    "--locked",
                    "--package",
                    "member",
                    "--target",
                    "x86_64-unknown-linux-gnu",
                    "--no-cfg-coverage",
                    "--no-cfg-coverage-nightly",
                    "--branch",
                    "--json",
                    "--output-path",
                    "/owned/report.json",
                    "nextest",
                    "--cargo-profile",
                    "test",
                    "--config-file",
                    "/owned/nextest.toml",
                    "--ignore-default-filter",
                    "--no-fail-fast",
                    "-E",
                    "package(=member) & test(=tests::member)",
                ]
                .map(str::to_owned)
            );
        }
    }

    pub(in crate::adapters::coverage) mod execute_task {
        use super::super::{Error, Run, execute_task, run_with};
        use super::{
            Cancelling, Failing, Fixed, context, expected_request, foreign_task, observation,
            succeeding, task,
        };
        use crate::model::task::{FailedExit, Withheld};
        use crate::process::{
            Cancellation, CancelledChild, ChildExecution, ChildResult, Completion,
        };
        use core::cell::RefCell;
        use core::num::NonZeroU8;
        use std::fs;
        use tempfile::tempdir;

        /// Replays every execute-task scenario in either generated order.
        pub(in crate::adapters::coverage) fn scenario_matrix(reverse: bool) -> usize {
            let mut scenarios: [fn(); 9] = [
                preserves_the_exact_unit_command_observation_and_export,
                preserves_the_exact_property_command_observation_and_export,
                refuses_success_without_the_expected_report,
                preserves_failed_child_command_and_diagnostics,
                withholds_a_cancelled_run_before_starting_a_child,
                refuses_a_non_coverage_task_before_artifact_creation,
                refuses_an_uncreatable_artifact_directory,
                retains_a_child_execution_refusal,
                withholds_an_admitted_child_cancelled_after_constructive_reap,
            ];
            if reverse {
                scenarios.reverse();
            }
            let total = scenarios.len();
            for scenario in scenarios {
                scenario();
            }
            total
        }

        #[test]
        fn replays_every_scenario_in_reverse_order() {
            assert_eq!(scenario_matrix(true), 9);
        }

        #[test]
        fn preserves_the_exact_unit_command_observation_and_export() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("unit"));
            let export = r#"{"data":["unit"]}"#;
            let executor = succeeding(&owned, export);
            let expected_request = expected_request(&owned, "tests::double::doubles_two");
            let expected = Run::Exported {
                command: expected_request.rendered(),
                observation: observation(),
                report: owned.report_path(),
                export: export.to_owned(),
            };

            let outcome = execute_task(&executor, &owned, &task(true), &Cancellation::new())
                .expect("the coverage run must complete");

            assert_eq!(executor.requests.borrow().as_slice(), [expected_request]);
            assert_eq!(outcome, expected);
            assert!(
                owned.target_directory().is_dir() && owned.report_directory().is_dir(),
                "the adapter must deliberately create both task-owned directories"
            );
        }

        #[test]
        fn preserves_the_exact_property_command_observation_and_export() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("property"));
            let export = r#"{"data":["property"]}"#;
            let executor = succeeding(&owned, export);
            let expected_request = expected_request(&owned, "proptests::double::holds");
            let expected = Run::Exported {
                command: expected_request.rendered(),
                observation: observation(),
                report: owned.report_path(),
                export: export.to_owned(),
            };

            let outcome = execute_task(&executor, &owned, &task(false), &Cancellation::new())
                .expect("the coverage run must complete");

            assert_eq!(executor.requests.borrow().as_slice(), [expected_request]);
            assert_eq!(outcome, expected);
        }

        #[test]
        fn refuses_success_without_the_expected_report() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("unit"));
            let executor = Fixed {
                result: ChildResult {
                    completion: Completion::Succeeded,
                    observation: observation(),
                },
                export: None,
                requests: RefCell::new(Vec::new()),
            };
            let report = owned.report_path();

            let error = execute_task(&executor, &owned, &task(true), &Cancellation::new())
                .expect_err("a missing report must refuse the run");
            let detail = fs::read_to_string(&report)
                .expect_err("the report must still be absent")
                .to_string();
            let request = executor
                .requests
                .borrow()
                .first()
                .cloned()
                .expect("one request must be issued");
            let expected = Error::Report {
                command: request.rendered(),
                report,
                detail,
                observation: Box::new(observation()),
            };

            assert_eq!(error, expected);
        }

        #[test]
        fn preserves_failed_child_command_and_diagnostics() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("unit"));
            let executor = Fixed {
                result: ChildResult {
                    completion: Completion::Failed {
                        exit: FailedExit::Code {
                            code: NonZeroU8::MIN,
                        },
                    },
                    observation: observation(),
                },
                export: None,
                requests: RefCell::new(Vec::new()),
            };

            let expected_request = expected_request(&owned, "tests::double::doubles_two");
            let expected = Error::RunFailed {
                command: expected_request.rendered(),
                exit: FailedExit::Code {
                    code: NonZeroU8::MIN,
                },
                observation: Box::new(observation()),
            };

            let error = execute_task(&executor, &owned, &task(true), &Cancellation::new())
                .expect_err("a failed child must refuse the run");

            assert_eq!(executor.requests.borrow().as_slice(), [expected_request]);
            assert_eq!(error, expected);
        }

        #[test]
        fn withholds_a_cancelled_run_before_starting_a_child() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("unit"));
            let executor = succeeding(&owned, "{}");
            let cancellation = Cancellation::new();
            cancellation.request();

            let outcome = execute_task(&executor, &owned, &task(true), &cancellation)
                .expect("a cancelled run reports itself");

            assert_eq!(executor.requests.borrow().len(), 0);
            assert_eq!(
                outcome,
                Run::Withheld {
                    reason: Withheld::Cancelled
                }
            );
            assert!(
                !owned.target_directory().exists() && !owned.report_directory().exists(),
                "a withheld run must not create task artifacts"
            );
        }

        #[test]
        fn refuses_a_non_coverage_task_before_artifact_creation() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("foreign"));

            let error = execute_task(&Failing, &owned, &foreign_task(), &Cancellation::new())
                .expect_err("a non-coverage task must refuse");

            assert!(matches!(error, Error::ForeignScope { .. }));
            assert!(!owned.target_directory().exists());
        }

        #[test]
        fn refuses_an_uncreatable_artifact_directory() {
            let root = tempdir().expect("the temporary root must build");
            let blocked = root.path().join("blocked");
            fs::write(&blocked, "not a directory").expect("the blocking file must be written");
            let owned = context(blocked);

            let error = execute_task(&Failing, &owned, &task(true), &Cancellation::new())
                .expect_err("an uncreatable artifact directory must refuse");

            assert!(matches!(error, Error::Directory { .. }));
        }

        #[test]
        fn retains_a_child_execution_refusal() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("child"));

            let error = execute_task(&Failing, &owned, &task(true), &Cancellation::new())
                .expect_err("a child execution refusal must propagate");

            assert!(matches!(error, Error::Child { .. }));
        }

        #[test]
        fn withholds_an_admitted_child_cancelled_after_constructive_reap() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("unit"));
            let executor = Cancelling {
                requests: RefCell::new(Vec::new()),
            };
            let cancellation = Cancellation::new();

            let outcome = run_with(
                &executor,
                &owned,
                &task(true),
                &cancellation,
                |cancelling_executor, request, cancellation_token| {
                    cancelling_executor
                        .requests
                        .borrow_mut()
                        .push(request.clone());
                    cancellation_token.request();
                    Ok(ChildExecution::Cancelled(
                        CancelledChild::started_and_reaped(
                            request.clone(),
                            ChildResult {
                                completion: Completion::Succeeded,
                                observation: observation(),
                            },
                            cancellation_token,
                        )
                        .expect("the injected cancellation must be requested"),
                    ))
                },
            )
            .expect("admitted cancellation must remain a terminal state");

            assert_eq!(
                outcome,
                Run::Withheld {
                    reason: Withheld::Cancelled
                }
            );
            assert_eq!(
                executor.requests.borrow().as_slice(),
                [expected_request(&owned, "tests::double::doubles_two")]
            );
            assert!(cancellation.requested());
            assert!(owned.target_directory().is_dir() && owned.report_directory().is_dir());
        }
    }

    pub(super) mod coverage_runner {
        pub(in crate::adapters::coverage) mod new {
            use super::super::super::{CoverageExecution, CoverageRunner};
            use super::super::{absolute, context, plan_with_jobs};
            use crate::coverage::TargetSpan;
            use crate::model::repository::ObjectId;
            use core::num::NonZeroUsize;
            use std::path::Path;
            use tempfile::tempdir;

            /// Builds the same valid execution topology under one owned root.
            fn execution(root: &Path, concurrency: NonZeroUsize) -> CoverageExecution {
                let plan = plan_with_jobs(concurrency);
                let entries = plan
                    .plan()
                    .tasks()
                    .iter()
                    .zip([root.join("property"), root.join("unit")])
                    .map(|(task, task_root)| {
                        let file = absolute("/workspace/src/lib.rs");
                        let target = TargetSpan::of(file, &"x".repeat(32), task.target().id().span)
                            .expect("the target span must build");
                        (task.id().clone(), context(task_root), target)
                    })
                    .collect();
                let after_tree = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                    .expect("the after tree must parse");
                CoverageExecution::new(after_tree, plan, entries).expect("the execution must build")
            }

            /// Proves construction retains its exact inputs and excludes reports.
            pub(in crate::adapters::coverage) fn preserves_inputs_and_empty_reports(
                expected_executor: u8,
                concurrency: NonZeroUsize,
            ) {
                let root = tempdir().expect("the temporary root must build");
                let expected_execution = execution(root.path(), concurrency);
                let input_execution = execution(root.path(), concurrency);

                let runner = CoverageRunner::new(input_execution, expected_executor, None);
                let CoverageRunner {
                    execution,
                    executor,
                    reports,
                    dependencies,
                } = runner;
                assert!(dependencies.is_none());

                assert_eq!(execution, expected_execution);
                assert_eq!(executor, expected_executor);
                assert!(
                    reports
                        .into_inner()
                        .expect("the new report collection must be usable")
                        .is_empty()
                );
            }

            #[test]
            fn retains_the_execution_and_executor_with_no_reports() {
                preserves_inputs_and_empty_reports(7, NonZeroUsize::MIN);
            }
        }

        pub(in crate::adapters::coverage) mod run_all_with_cancellation {
            use super::super::super::{CoverageExecution, CoverageRunner};
            use super::super::coverage_execution::{COVERED, Concurrent};
            use super::super::{absolute, context, plan_with_jobs};
            use crate::coverage::TargetSpan;
            use crate::model::repository::ObjectId;
            use crate::model::task::{TerminalState, Withheld};
            use crate::process::Cancellation;
            use core::num::NonZeroUsize;
            use tempfile::tempdir;

            /// Arranges a runner with pre-requested cancellation.
            pub(in crate::adapters::coverage) fn pre_requested_cancellation(
                concurrency: NonZeroUsize,
            ) -> (CoverageRunner<Concurrent>, Cancellation) {
                let root = tempdir().expect("the temporary root must build");
                let plan = plan_with_jobs(concurrency);
                let entries = plan
                    .plan()
                    .tasks()
                    .iter()
                    .zip([root.path().join("property"), root.path().join("unit")])
                    .map(|(task, task_root)| {
                        let file = absolute("/workspace/src/lib.rs");
                        let target = TargetSpan::of(file, &"x".repeat(32), task.target().id().span)
                            .expect("the target span must build");
                        (task.id().clone(), context(task_root), target)
                    })
                    .collect();
                let after_tree = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                    .expect("the after tree must parse");
                let execution = CoverageExecution::new(after_tree, plan, entries)
                    .expect("the execution must build");
                let executor = Concurrent::recording(COVERED);
                let runner = CoverageRunner::new(execution, executor, None);
                let cancellation = Cancellation::new();
                cancellation.interrupt();

                (runner, cancellation)
            }

            #[test]
            fn preserves_caller_cancellation_without_starting_a_report_child() {
                let (runner, cancellation) = pre_requested_cancellation(NonZeroUsize::MIN);

                let outcomes = runner.run_all_with_cancellation(&cancellation);

                assert_eq!(
                    outcomes
                        .iter()
                        .map(|outcome| &outcome.state)
                        .collect::<Vec<_>>(),
                    [
                        &TerminalState::Withheld {
                            reason: Withheld::Unstarted,
                        },
                        &TerminalState::Withheld {
                            reason: Withheld::Unstarted,
                        },
                    ]
                );
                assert_eq!(
                    runner.reports().expect("the reports must remain readable"),
                    []
                );
                assert!(
                    runner
                        .executor
                        .requests()
                        .lock()
                        .expect("the request lock must remain readable")
                        .is_empty()
                );
            }
        }

        pub(in crate::adapters::coverage) mod reports {
            use super::super::super::{CoverageExecution, CoverageRunner, TaskReport};
            use super::super::{absolute, context, plan};
            use crate::coverage::TargetSpan;
            use crate::failure::FailureClass;
            use crate::model::repository::ObjectId;
            use crate::model::task::TaskId;
            use crate::process::ProcessExecutor;
            use crate::scheduler::RunnerFailure;
            use std::path::PathBuf;
            use std::thread;
            use tempfile::{TempDir, tempdir};

            /// One empty report collection over a valid execution.
            fn runner() -> (TempDir, CoverageRunner<ProcessExecutor>, Vec<TaskId>) {
                let root = tempdir().expect("the temporary root must build");
                let plan = plan();
                let task_ids = plan
                    .plan()
                    .tasks()
                    .iter()
                    .map(|task| task.id().clone())
                    .collect();
                let entries = plan
                    .plan()
                    .tasks()
                    .iter()
                    .zip([root.path().join("property"), root.path().join("unit")])
                    .map(|(task, task_root)| {
                        let file = absolute("/workspace/src/lib.rs");
                        let target = TargetSpan::of(file, &"x".repeat(32), task.target().id().span)
                            .expect("the target span must build");
                        (task.id().clone(), context(task_root), target)
                    })
                    .collect();
                let after_tree = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                    .expect("the after tree must parse");
                let execution = CoverageExecution::new(after_tree, plan, entries)
                    .expect("the execution must build");
                (
                    root,
                    CoverageRunner::new(execution, ProcessExecutor, None),
                    task_ids,
                )
            }

            /// Exercises successful and poisoned reads with the requested insertion order.
            pub(in crate::adapters::coverage) fn scenario_matrix(reverse: bool) -> usize {
                preserves_canonical_order(reverse);
                refuses_a_poisoned_collection();
                2
            }

            #[test]
            fn preserves_every_report_scenario() {
                assert_eq!(scenario_matrix(false), 2);
            }

            /// Inserts every report in the requested order and proves canonical output.
            fn preserves_canonical_order(reverse: bool) {
                let (_root, runner, mut task_ids) = runner();
                if reverse {
                    task_ids.reverse();
                }
                for (position, task_id) in task_ids.iter().enumerate() {
                    runner
                        .reports
                        .lock()
                        .expect("the report lock must remain usable")
                        .insert(
                            task_id.clone(),
                            TaskReport::new(
                                format!("cargo llvm-cov {position}"),
                                PathBuf::from(format!("/owned/{position}/coverage.json")),
                                format!("coverage report {position}"),
                            ),
                        );
                }
                let mut expected = task_ids;
                expected.sort();

                let reports = runner.reports().expect("the reports must remain readable");
                let actual: Vec<_> = reports
                    .into_iter()
                    .map(|(task_id, _report)| task_id)
                    .collect();

                assert_eq!(actual, expected);
            }

            #[test]
            fn preserves_reports_in_canonical_order() {
                preserves_canonical_order(true);
            }

            #[expect(
                clippy::panic,
                reason = "the test must poison the report lock to exercise its refusal"
            )]
            #[test]
            fn refuses_a_poisoned_collection() {
                let (_root, runner, _task_ids) = runner();
                thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            let _guard = runner
                                .reports
                                .lock()
                                .expect("the report lock must begin usable");
                            panic!("poison the report lock");
                        })
                        .join()
                        .expect_err("the arranged worker must panic");
                });
                let expected = RunnerFailure::new(
                    FailureClass::Internal,
                    "the coverage report lock was poisoned",
                );

                let error = runner
                    .reports()
                    .expect_err("a poisoned report collection must be refused");

                assert_eq!(error, expected);
            }
        }

        pub(in super::super) mod task_runner {
            mod run {
                use super::super::super::super::{CoverageExecution, CoverageRunner};
                use super::super::super::coverage_execution::task_runner_scenario_matrix;
                use super::super::super::{plan, task};
                use crate::failure::FailureClass;
                use crate::model::repository::ObjectId;
                use crate::process::{Cancellation, ProcessExecutor};
                use crate::scheduler::{RunnerFailure, TaskRunner};
                use std::collections::BTreeMap;

                use super::super::super::coverage_execution::{
                    COVERED, dependency_copy_fixture, fallback_fixture,
                };
                use crate::model::task::{TerminalState, Withheld};
                use rustix::io::Errno;
                use std::collections::BTreeSet;
                use std::ffi::OsString;
                use std::fs;
                use std::io::{self, ErrorKind};
                #[test]
                fn copies_dependencies_without_profiles() {
                    let fixture = dependency_copy_fixture();
                    let expected_requests = vec![fixture.expected_request.clone()];

                    let result =
                        TaskRunner::run(&fixture.runner, &fixture.task, &Cancellation::new());

                    assert_eq!(result.expect("coverage"), fixture.expected_state);
                    assert_eq!(
                        fixture.runner.reports().expect("reports"),
                        fixture.expected_reports
                    );
                    assert_eq!(
                        &*fixture.runner.executor.requests.lock().expect("requests"),
                        &expected_requests
                    );
                    assert_eq!(
                        fs::symlink_metadata(
                            fixture
                                .target
                                .join("debug/deps/dependency-000000000000abcd.profraw")
                        )
                        .expect_err("profiles stay excluded")
                        .kind(),
                        ErrorKind::NotFound
                    );
                    for (path, bytes) in &fixture.files {
                        assert!(fs::symlink_metadata(path).expect("file kind").is_file());
                        assert_eq!(&fs::read(path).expect("file bytes"), bytes);
                    }
                    for (path, names) in &fixture.directories {
                        assert!(fs::symlink_metadata(path).expect("directory kind").is_dir());
                        assert_eq!(
                            &fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            names
                        );
                    }
                }

                #[test]
                fn withholds_before_dependency_copy() {
                    let fixture = fallback_fixture();
                    let cancellation = Cancellation::new();
                    cancellation.request();
                    let expected = TerminalState::Withheld {
                        reason: Withheld::Cancelled,
                    };

                    let result = TaskRunner::run(&fixture.runner, &fixture.task, &cancellation);

                    assert_eq!(result.expect("withheld"), expected);
                    assert!(fixture.runner.reports().expect("reports").is_empty());
                    assert!(
                        fixture
                            .runner
                            .executor
                            .requests
                            .lock()
                            .expect("requests")
                            .is_empty()
                    );
                    assert_eq!(
                        fs::symlink_metadata(&fixture.target)
                            .expect_err("cancelled target remains absent")
                            .kind(),
                        ErrorKind::NotFound
                    );
                    assert_eq!(
                        fs::read_dir(fixture.root.path())
                            .expect("owned parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::new()
                    );
                }

                #[test]
                fn refuses_a_preexisting_dependency_parent() {
                    let fixture = fallback_fixture();
                    fs::create_dir_all(&fixture.task_root).expect("preexisting task parent");
                    let expected = RunnerFailure::new(
                        FailureClass::Tooling,
                        &format!(
                            "the coverage directory {} could not be created: {}",
                            fixture.task_root.display(),
                            io::Error::from_raw_os_error(Errno::EXIST.raw_os_error())
                        ),
                    );

                    let result =
                        TaskRunner::run(&fixture.runner, &fixture.task, &Cancellation::new());

                    assert_eq!(result, Err(expected));
                    assert!(fixture.runner.reports().expect("reports").is_empty());
                    assert!(
                        fixture
                            .runner
                            .executor
                            .requests
                            .lock()
                            .expect("requests")
                            .is_empty()
                    );
                    assert_eq!(
                        fs::symlink_metadata(&fixture.target)
                            .expect_err("refused target remains absent")
                            .kind(),
                        ErrorKind::NotFound
                    );
                    assert!(
                        fs::symlink_metadata(&fixture.task_root)
                            .expect("existing parent kind")
                            .is_dir()
                    );
                    assert_eq!(
                        fs::read_dir(&fixture.task_root)
                            .expect("existing parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::new()
                    );
                    assert_eq!(
                        fs::read_dir(fixture.root.path())
                            .expect("owned parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::from([OsString::from("property")])
                    );
                }

                #[test]
                fn keeps_cold_fallback_authoritative() {
                    let fixture = fallback_fixture();
                    let expected_requests = vec![fixture.expected_request.clone()];

                    let result =
                        TaskRunner::run(&fixture.runner, &fixture.task, &Cancellation::new());

                    assert_eq!(result.expect("cold coverage"), fixture.expected_state);
                    assert_eq!(
                        fixture.runner.reports().expect("reports"),
                        fixture.expected_reports
                    );
                    assert_eq!(
                        &*fixture.runner.executor.requests.lock().expect("requests"),
                        &expected_requests
                    );
                    assert!(
                        fs::symlink_metadata(&fixture.target)
                            .expect("target kind")
                            .is_dir()
                    );
                    assert_eq!(
                        fs::read_dir(&fixture.target)
                            .expect("cold target")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::new()
                    );
                    assert!(
                        fs::symlink_metadata(&fixture.report)
                            .expect("report kind")
                            .is_file()
                    );
                    assert_eq!(
                        fs::read(&fixture.report).expect("export"),
                        COVERED.as_bytes()
                    );
                    assert_eq!(
                        fs::read_dir(fixture.report.parent().expect("report parent"))
                            .expect("reports")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::from([OsString::from("coverage.json")])
                    );
                    assert_eq!(
                        fs::read_dir(&fixture.task_root)
                            .expect("task parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::from([OsString::from("target"), OsString::from("report")])
                    );
                    assert_eq!(
                        fs::read_dir(fixture.root.path())
                            .expect("owned parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::from([OsString::from("property")])
                    );
                }

                #[test]
                fn preserves_every_terminal_scenario() {
                    assert_eq!(task_runner_scenario_matrix(false), 7);
                }

                #[test]
                fn refuses_a_task_without_an_execution_input() {
                    let after_tree = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                        .expect("the after tree must parse");
                    let execution = CoverageExecution {
                        after_tree,
                        plan: plan(),
                        inputs: BTreeMap::new(),
                    };
                    let runner = CoverageRunner::new(execution, ProcessExecutor, None);
                    let task = task(true);
                    let expected = RunnerFailure::new(
                        FailureClass::Internal,
                        "a coverage task owns no execution input",
                    );

                    let error = TaskRunner::run(&runner, &task, &Cancellation::new())
                        .expect_err("a missing execution input must refuse the task");

                    assert_eq!(error, expected);
                }
            }
        }
    }

    #[expect(
        clippy::panic,
        reason = "let-else destructuring in tests refuses with a panic by design"
    )]
    pub(in crate::adapters::coverage) mod verified_run {
        use super::super::{Error, TaskResult, verified_run};
        use super::{Failing, context, observation, plan, succeeding};
        use crate::coverage::{Error as CoverageError, TargetSpan};
        use crate::failure::FailureClass;
        use crate::model::repository::AbsolutePath;
        use crate::model::task::{TerminalState, Withheld};
        use crate::process::{Cancellation, ChildResult, Completion};
        use core::error::Error as _;
        use tempfile::tempdir;

        const COVERED: &str = r#"{"data":[{"files":[{"branches":[],"mcdc_records":[],
            "expansions":[],"filename":"/workspace/src/lib.rs",
            "segments":[[1,1,1,true,true,false]],"summary":{}}],"functions":[{
            "branches":[],"mcdc_records":[],"count":1,
            "filenames":["/workspace/src/lib.rs"],"name":"double",
            "regions":[[1,1,1,33,1,0,0,0]]}],"totals":{}}],
            "type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// Replays every verified-run scenario from a generated starting
        /// position while preserving the complete scenario set.
        pub(in crate::adapters::coverage) fn scenario_matrix(reverse: bool) -> usize {
            let mut scenarios: [fn(); 5] = [
                retains_an_execution_refusal,
                preserves_one_child_through_one_source_level_verdict,
                preserves_the_observation_when_attribution_refuses,
                retains_a_parse_refusal,
                retains_prestart_cancellation,
            ];
            if reverse {
                scenarios.reverse();
            }
            let total = scenarios.len();
            for scenario in scenarios {
                scenario();
            }
            total
        }

        #[test]
        fn replays_every_scenario_in_reverse_order() {
            assert_eq!(scenario_matrix(true), 5);
        }

        #[test]
        fn retains_an_execution_refusal() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("unit"));
            let plan = plan();
            let task = plan.plan().tasks().first().expect("one task must exist");
            let file =
                AbsolutePath::parse("/workspace/src/lib.rs").expect("the target path must parse");
            let target = TargetSpan::of(file, &"x".repeat(32), task.target().id().span)
                .expect("the target span must build");

            let error = verified_run(&Failing, &owned, &plan, task, &target, &Cancellation::new())
                .expect_err("a child execution refusal must propagate");

            assert!(matches!(error, Error::Child { .. }));
        }

        #[test]
        fn preserves_one_child_through_one_source_level_verdict() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("unit"));
            let executor = succeeding(&owned, COVERED);
            let plan = plan();
            let task = plan.plan().tasks().first().expect("one task must exist");
            let file =
                AbsolutePath::parse("/workspace/src/lib.rs").expect("the target path must parse");
            let target = TargetSpan::of(file, &"x".repeat(32), task.target().id().span)
                .expect("the target span must build");

            let result = verified_run(
                &executor,
                &owned,
                &plan,
                task,
                &target,
                &Cancellation::new(),
            )
            .expect("the coverage task must reach judgment");

            let TaskResult::Observed { state, summary, .. } = result else {
                panic!("the task must produce a verdict");
            };
            let TerminalState::Passed { observation: found } = *state else {
                panic!("the covered target must pass");
            };
            assert_eq!(found.stdout(), observation().stdout());
            assert_eq!(found.stderr(), observation().stderr());
            assert_eq!(
                found.coverage_claim().map(|claim| claim.kind()),
                Some("source-level-union")
            );
            assert_eq!(
                summary,
                "the coverage verdict is a source-level union over 1 generated function; \
                 it does not establish an individual verdict for any generated function, \
                 monomorphization, or instance\n\
                 every enforced coverage item in the target's span executed\n"
            );
        }

        #[test]
        fn preserves_the_observation_when_attribution_refuses() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("unit"));
            let executor = succeeding(&owned, COVERED);
            let plan = plan();
            let task = plan.plan().tasks().first().expect("one task must exist");
            let file =
                AbsolutePath::parse("/workspace/src/other.rs").expect("the target path must parse");
            let target = TargetSpan::of(file, &"x".repeat(32), task.target().id().span)
                .expect("the target span must build");
            let expected = Error::Coverage {
                source: CoverageError::NoGeneratedFunction {
                    file: target.file.clone(),
                    location: target.location,
                },
                observation: Box::new(observation()),
            };

            let error = verified_run(
                &executor,
                &owned,
                &plan,
                task,
                &target,
                &Cancellation::new(),
            )
            .expect_err("coverage for another file must refuse attribution");

            assert_eq!(error, expected);
            assert_eq!(error.class(), FailureClass::Tooling);
            assert!(error.source().is_some());
            assert!(!error.to_string().is_empty());
            assert_eq!(
                error.into_child_result(),
                Some(ChildResult {
                    completion: Completion::Succeeded,
                    observation: observation(),
                })
            );
        }

        #[test]
        fn retains_a_parse_refusal() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("unit"));
            let plan = plan();
            let task = plan.plan().tasks().first().expect("one task must exist");
            let file =
                AbsolutePath::parse("/workspace/src/lib.rs").expect("the target path must parse");
            let target = TargetSpan::of(file, &"x".repeat(32), task.target().id().span)
                .expect("the target span must build");

            let malformed = succeeding(&owned, "not coverage JSON");
            let error = verified_run(
                &malformed,
                &owned,
                &plan,
                task,
                &target,
                &Cancellation::new(),
            )
            .expect_err("a malformed export must refuse");
            assert!(matches!(error, Error::Coverage { .. }));
        }

        #[test]
        fn retains_prestart_cancellation() {
            let root = tempdir().expect("the temporary root must build");
            let owned = context(root.path().join("unit"));
            let plan = plan();
            let task = plan.plan().tasks().first().expect("one task must exist");
            let file =
                AbsolutePath::parse("/workspace/src/lib.rs").expect("the target path must parse");
            let target = TargetSpan::of(file, &"x".repeat(32), task.target().id().span)
                .expect("the target span must build");

            let cancelled = Cancellation::new();
            cancelled.request();
            let result = verified_run(
                &succeeding(&owned, COVERED),
                &owned,
                &plan,
                task,
                &target,
                &cancelled,
            )
            .expect("prestart cancellation must be retained");
            assert_eq!(
                result,
                TaskResult::Withheld {
                    reason: Withheld::Cancelled,
                }
            );
        }
    }

    mod input_path {
        use super::super::{Error, input_path};
        use super::absolute;

        #[test]
        fn refuses_a_noncanonical_suffix() {
            let root = absolute("/workspace");
            let expected = Error::InputPath {
                path: "/workspace/..".to_owned(),
                detail: "path segment is malformed: traversal components are not part of a canonical path"
                    .to_owned(),
            };

            let result = input_path(&root, "..");

            assert_eq!(result, Err(expected));
        }
    }

    pub(super) mod task_report {
        mod command {
            use super::super::super::TaskReport;
            use std::path::PathBuf;

            #[test]
            fn returns_the_exact_child_command() {
                let report = TaskReport::new(
                    "cargo llvm-cov".to_owned(),
                    PathBuf::from("/owned/report/coverage.json"),
                    "fully covered".to_owned(),
                );

                let command = report.command();

                assert_eq!(command, "cargo llvm-cov");
            }
        }

        mod human {
            use super::super::super::TaskReport;
            use super::super::task;
            use std::path::PathBuf;

            #[test]
            fn renders_one_exact_human_task_report() {
                let task = task(true);
                let report = TaskReport::new(
                    "cargo llvm-cov --branch".to_owned(),
                    PathBuf::from("/owned/unit/report/coverage.json"),
                    "every enforced coverage item executed\n".to_owned(),
                );
                let expected = "rust-test-isolator: coverage task double#coverage-unit\n\
                    rust-test-isolator: coverage command cargo llvm-cov --branch\n\
                    rust-test-isolator: coverage report /owned/unit/report/coverage.json\n\
                    every enforced coverage item executed\n";

                let human = report.human(task.id());

                assert_eq!(human, expected);
            }
        }

        mod path {
            use super::super::super::TaskReport;
            use std::path::{Path, PathBuf};

            #[test]
            fn returns_the_exact_report_path() {
                let report = TaskReport::new(
                    "cargo llvm-cov".to_owned(),
                    PathBuf::from("/owned/report/coverage.json"),
                    "fully covered".to_owned(),
                );

                let path = report.path();

                assert_eq!(path, Path::new("/owned/report/coverage.json"));
            }
        }

        mod summary {
            use super::super::super::TaskReport;
            use std::path::PathBuf;

            #[test]
            fn returns_the_exact_multiline_summary() {
                let expected = "the coverage verdict is a source-level union\n\
                    every enforced coverage item executed\n";
                let report = TaskReport::new(
                    "cargo llvm-cov".to_owned(),
                    PathBuf::from("/owned/report/coverage.json"),
                    expected.to_owned(),
                );

                let summary = report.summary();

                assert_eq!(summary, expected);
            }
        }
    }

    pub(in crate::adapters::coverage) mod coverage_execution {
        #[cfg(unix)]
        pub(in crate::adapters::coverage) mod preparation_fixture {
            use super::super::super::{Context, CoverageExecution};
            use super::super::{absolute, configuration};
            use crate::adapters::coverage::BRANCH_TOOLCHAIN;
            use crate::build_cache::{Seed, private_root};
            use crate::contracts::inventory::{SUPPORTED_RUNNER, parse};
            use crate::contracts::map::map_all;
            use crate::coverage::TargetSpan;
            use crate::dependency_seed::{fixture_unit, seed};
            use crate::model::function::{
                CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
                ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind,
                TargetName, Visibility,
            };
            use crate::model::repository::{
                AbsolutePath, BuildConfiguration, ToolVersions, fixture_cargo_execution_inputs,
            };
            use crate::model::repository::{
                ObjectId, RepositoryPath, ToolName, ToolProbe, Version,
            };
            use crate::model::task::{FailedExit, JobLimit, Observation};
            use crate::plan::CoveragePlan;
            use crate::plan::plan_coverage;
            use crate::process::{
                CancellableChildExecution, Cancellation, ChildRequest, ChildResult, Completion,
                Error as ProcessError, Executor, StdoutCapture, default_execute_cancellable,
            };
            use core::cell::RefCell;
            use core::num::{NonZeroU8, NonZeroUsize};
            use core::slice::from_ref;
            use std::collections::BTreeSet;
            use std::ffi::OsString;
            use std::fs;
            use std::path::{Path, PathBuf};
            use tempfile::TempDir;

            #[derive(Clone, Copy, Debug)]
            pub(in crate::adapters::coverage) enum Case {
                Succeeded,
                DriverFailed,
                SpawnFailed,
                CancelDuring,
                CancelAfter,
            }

            #[derive(Debug)]
            pub(in crate::adapters::coverage) struct Compiler {
                pub case: Case,
                pub donor: PathBuf,
                pub immutable: PathBuf,
                pub requests: RefCell<Vec<(ChildRequest, bool)>>,
                pub workspace: PathBuf,
            }

            impl Executor for Compiler {
                #[expect(
                    clippy::unwrap_in_result,
                    reason = "the deterministic compiler fixture must fail loudly on setup errors"
                )]
                fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                    if matches!(self.case, Case::SpawnFailed) {
                        return Err(ProcessError::Spawn {
                            command: request.rendered(),
                            detail: "unavailable".to_owned(),
                        });
                    }
                    let target = request
                        .environment
                        .iter()
                        .find(|(name, _)| name == "CARGO_TARGET_DIR")
                        .map(|(_, value)| PathBuf::from(value))
                        .expect("target");
                    let restored = target
                        .join("debug/deps/libdependency-000000000000abcd.rlib")
                        .is_file();
                    self.requests.borrow_mut().push((request.clone(), restored));
                    if !restored {
                        seed(
                            &self.donor,
                            &target,
                            &self.workspace,
                            from_ref(&self.immutable),
                        )
                        .expect("compiler dependencies");
                    }
                    Ok(ChildResult {
                        completion: if matches!(self.case, Case::DriverFailed) {
                            Completion::Failed {
                                exit: FailedExit::Code {
                                    code: NonZeroU8::MIN,
                                },
                            }
                        } else {
                            Completion::Succeeded
                        },
                        observation: Observation::blank(),
                    })
                }

                fn execute_cancellable(
                    &self,
                    request: &ChildRequest,
                    cancellation: &Cancellation,
                ) -> Result<CancellableChildExecution, ProcessError> {
                    if matches!(self.case, Case::CancelDuring) {
                        cancellation.request();
                    }
                    let result = default_execute_cancellable(self, request, cancellation);
                    if matches!(self.case, Case::CancelAfter) {
                        cancellation.request();
                    }
                    result
                }
            }

            #[derive(Debug)]
            pub(in crate::adapters::coverage) struct PreparationFixture {
                pub _temporary: TempDir,
                pub _owned_directory: TempDir,
                pub _owned: AbsolutePath,
                pub target: PathBuf,
                pub donor: PathBuf,
                pub immutable: TempDir,
                pub immutable_roots: Vec<PathBuf>,
                pub cache_root: PathBuf,
                pub cache: Seed,
                pub _configuration: BuildConfiguration,
                pub tools: ToolVersions,
                pub execution: CoverageExecution,
                pub _workspace_directory: TempDir,
                pub cancellation: Cancellation,
                pub frame: DependencyFrame,
                pub owned_frame: (PathBuf, bool, BTreeSet<OsString>),
                pub publication: DependencyFrame,
                pub manifest_rows: Vec<(PathBuf, u64)>,
                pub manifest_size: u64,
                pub expected_request: ChildRequest,
            }

            impl PreparationFixture {
                /// Arranges the expected private copy and its immediate parent name.
                pub(in crate::adapters::coverage) fn arrange_private_dependency_frame(&mut self) {
                    let cloned = cloned_dependency_frame(&self.donor, &self.target);
                    self.frame.files.extend(cloned.files);
                    self.frame.directories.extend(cloned.directories);
                    self.owned_frame
                        .2
                        .insert(OsString::from("coverage-build-seed"));
                }

                /// Configures the fake child; the owning leaf calls the genuine adapter operation.
                pub(in crate::adapters::coverage) fn compiler(
                    &self,
                    case: Case,
                    workspace: &AbsolutePath,
                ) -> Compiler {
                    Compiler {
                        case,
                        donor: self.donor.clone(),
                        immutable: self.immutable.path().to_path_buf(),
                        requests: RefCell::new(Vec::new()),
                        workspace: PathBuf::from(workspace.to_string()),
                    }
                }
                /// Arranges the valid zero-task execution without an invocation Context.
                pub(in crate::adapters::coverage) fn empty_execution(&self) -> CoverageExecution {
                    let runner = Version::parse(SUPPORTED_RUNNER).expect("runner version");
                    let inventory = parse(r#"{"test-count":0,"rust-suites":{}}"#, &runner)
                        .expect("empty inventory");
                    let contracts = map_all(&[], &[], &inventory).expect("empty contracts");
                    let plan = plan_coverage(
                        &[],
                        &contracts,
                        &self.tools,
                        JobLimit::new(NonZeroUsize::MIN).expect("jobs"),
                        false,
                    )
                    .expect("empty plan");
                    CoverageExecution::new(
                        ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").expect("tree"),
                        plan,
                        Vec::new(),
                    )
                    .expect("sealed empty execution")
                }
            }

            /// Constructs the independent expected driver request from arranged paths.
            #[expect(
                clippy::single_call_fn,
                reason = "one Arrange fixture owns this data construction"
            )]
            fn preparation_request(
                configuration: &BuildConfiguration,
                owned: &Path,
                target: &Path,
                workspace: &AbsolutePath,
            ) -> ChildRequest {
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec![
                        "llvm-cov",
                        "nextest",
                        "--locked",
                        "--no-report",
                        "--no-cfg-coverage",
                        "--no-cfg-coverage-nightly",
                        "--branch",
                        "--target",
                        configuration.target.text(),
                        "--cargo-profile",
                        configuration.profile.name(),
                        "--config-file",
                        &owned
                            .join("rust-test-isolator-nextest.toml")
                            .to_string_lossy(),
                        "--ignore-default-filter",
                        "--no-tests",
                        "pass",
                        "-E",
                        "none()",
                        "--package",
                        "witness",
                    ]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                    directory: PathBuf::from(workspace.to_string()),
                    environment: vec![
                        (
                            "CARGO_TARGET_DIR".to_owned(),
                            target.to_string_lossy().into_owned(),
                        ),
                        (
                            "CARGO_BUILD_BUILD_DIR".to_owned(),
                            target.to_string_lossy().into_owned(),
                        ),
                        (
                            "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
                            owned.join("Cargo.lock").to_string_lossy().into_owned(),
                        ),
                        ("RUSTUP_TOOLCHAIN".to_owned(), BRANCH_TOOLCHAIN.to_owned()),
                    ],
                    stdout_capture: StdoutCapture::Diagnostic,
                }
            }

            /// Keeps the private source, donor and task roots alive for one adapter Act.
            pub(in crate::adapters::coverage) fn with_preparation_fixture<T>(
                leaf: impl FnOnce(&mut PreparationFixture, &AbsolutePath) -> T,
            ) -> T {
                let tools = versions();
                let configuration = configuration();
                let temporary = tempfile::tempdir().expect("root");
                let donor = temporary.path().join("donor");
                let immutable = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
                let lockfile = temporary.path().join("Cargo.lock");
                fs::write(&lockfile, b"locked resolution").expect("lock");
                let workspace_directory = tempfile::tempdir().expect("workspace");
                let workspace = absolute(workspace_directory.path());
                let owned_directory = tempfile::tempdir_in(temporary.path()).expect("owned");
                let cache_root = private_root(owned_directory.path()).expect("cache");
                let immutable_roots = vec![immutable.path().to_path_buf()];
                let cache = Seed::try_new(
                    &cache_root,
                    &PathBuf::from(workspace.to_string()),
                    &lockfile,
                    &configuration,
                    &tools,
                    fixture_cargo_execution_inputs(),
                    &immutable_roots,
                )
                .expect("seed");
                let owned = absolute(owned_directory.path());
                let owned_lockfile = owned_directory.path().join("Cargo.lock");
                fs::write(&owned_lockfile, b"locked resolution").expect("owned lock");
                let target = owned_directory.path().join("coverage-build-seed");
                let mut frame = dependency_frame(&donor, immutable.path());
                frame
                    .files
                    .push((lockfile, true, b"locked resolution".to_vec()));
                frame
                    .files
                    .push((owned_lockfile, true, b"locked resolution".to_vec()));
                let publication = publication_frame(&donor);
                let (manifest_rows, manifest_size) = publication_manifest(&publication);
                let expected_request = preparation_request(
                    &configuration,
                    owned_directory.path(),
                    &target,
                    &workspace,
                );
                let owned_frame = (
                    owned_directory.path().to_path_buf(),
                    true,
                    BTreeSet::from([
                        cache_root
                            .file_name()
                            .expect("cache basename")
                            .to_os_string(),
                        OsString::from("Cargo.lock"),
                    ]),
                );
                let execution = preparation_execution(&tools, &workspace, &owned, &configuration);
                let mut fixture = PreparationFixture {
                    _temporary: temporary,
                    _owned_directory: owned_directory,
                    _owned: owned,
                    target,
                    donor,
                    immutable,
                    immutable_roots,
                    cache_root,
                    cache,
                    _configuration: configuration,
                    tools,
                    execution,
                    _workspace_directory: workspace_directory,
                    cancellation: Cancellation::new(),
                    frame,
                    owned_frame,
                    publication,
                    manifest_rows,
                    manifest_size,
                    expected_request,
                };
                leaf(&mut fixture, &workspace)
            }
            #[expect(
                clippy::single_call_fn,
                reason = "one Arrange fixture owns this data construction"
            )]
            fn versions() -> ToolVersions {
                ToolVersions::from_probes(vec![
                    ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                        .expect("the Cargo probe must parse"),
                    ToolProbe::parse(
                        ToolName::CargoBranchCoverage,
                        "cargo 1.100.0-nightly (b2e9d5f9d 2026-09-02)",
                    )
                    .expect("the branch Cargo probe must parse"),
                    ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                        .expect("the compiler probe must parse"),
                    ToolProbe::parse(
                        ToolName::CargoNextest,
                        "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                    )
                    .expect("the runner probe must parse"),
                    ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.7")
                        .expect("the coverage probe must parse"),
                    ToolProbe::parse(
                        ToolName::RustcBranchCoverage,
                        "rustc 1.100.0-nightly (2e2b193f8 2026-09-02)",
                    )
                    .expect("the branch compiler probe must parse"),
                ])
                .expect("the tool table must build")
            }

            /// Independent expected dependency bytes, kinds and complete directory name sets.
            /// Filesystem entry order is unspecified; the fixed names and bytes are exact.
            #[cfg(unix)]
            #[derive(Debug)]
            pub(in crate::adapters::coverage) struct DependencyFrame {
                pub files: Vec<(PathBuf, bool, Vec<u8>)>,
                pub directories: Vec<(PathBuf, bool, BTreeSet<OsString>)>,
            }

            #[cfg(unix)]
            fn dependency_entries(donor: &Path, root: &Path) -> DependencyFrame {
                let fingerprint = "dependency-000000000000abcd";
                let fingerprint_directory = PathBuf::from("debug/.fingerprint").join(fingerprint);
                let deps = PathBuf::from("debug/deps");
                let files = [
                    fingerprint_directory.join("lib-dependency"),
                    fingerprint_directory.join("lib-dependency.json"),
                    deps.join(format!("{fingerprint}.d")),
                    deps.join(format!("lib{fingerprint}.rlib")),
                ]
                .map(|relative| {
                    let bytes = fs::read(donor.join(&relative)).expect("arranged donor bytes");
                    (root.join(relative), true, bytes)
                })
                .to_vec();
                let directories = [
                    ("", vec!["debug"]),
                    ("debug", vec![".fingerprint", "deps"]),
                    ("debug/.fingerprint", vec![fingerprint]),
                    (
                        "debug/.fingerprint/dependency-000000000000abcd",
                        vec!["lib-dependency", "lib-dependency.json"],
                    ),
                    (
                        "debug/deps",
                        vec![
                            "dependency-000000000000abcd.d",
                            "libdependency-000000000000abcd.rlib",
                        ],
                    ),
                ]
                .map(|(relative, names)| {
                    (
                        root.join(relative),
                        true,
                        names
                            .into_iter()
                            .map(OsString::from)
                            .collect::<BTreeSet<_>>(),
                    )
                })
                .to_vec();
                DependencyFrame { files, directories }
            }

            #[cfg(unix)]
            #[expect(
                clippy::single_call_fn,
                reason = "one Arrange fixture owns this data construction"
            )]
            fn dependency_frame(donor: &Path, immutable: &Path) -> DependencyFrame {
                let mut frame = dependency_entries(donor, donor);
                frame.files.push((
                    immutable.join("lib.rs"),
                    true,
                    b"pub fn value() -> u8 { 7 }".to_vec(),
                ));
                frame.directories.push((
                    immutable.to_path_buf(),
                    true,
                    BTreeSet::from([OsString::from("lib.rs")]),
                ));
                frame
            }

            #[cfg(unix)]
            #[expect(
                clippy::single_call_fn,
                reason = "one Arrange fixture owns this data construction"
            )]
            pub(in crate::adapters::coverage) fn cloned_dependency_frame(
                donor: &Path,
                target: &Path,
            ) -> DependencyFrame {
                let mut frame = dependency_entries(donor, target);
                frame.files.push((
                    target.join("CACHEDIR.TAG"),
                    true,
                    b"Signature: 8a477f597d28d172789f06886806bc55\n".to_vec(),
                ));
                let (_, _, names) = frame.directories.first_mut().expect("arranged target root");
                names.insert(OsString::from("CACHEDIR.TAG"));
                frame
            }

            #[cfg(unix)]
            #[expect(
                clippy::single_call_fn,
                reason = "one Arrange fixture owns this data construction"
            )]
            fn publication_frame(donor: &Path) -> DependencyFrame {
                let mut frame = dependency_entries(donor, Path::new(""));
                frame.files.push((
                    PathBuf::from("CACHEDIR.TAG"),
                    true,
                    b"Signature: 8a477f597d28d172789f06886806bc55\n".to_vec(),
                ));
                let (_, _, names) = frame
                    .directories
                    .first_mut()
                    .expect("arranged snapshot root");
                names.extend([
                    OsString::from("CACHEDIR.TAG"),
                    OsString::from("rti-seed-manifest.json"),
                ]);
                frame
            }

            /// Manifest rows have unspecified order; sorted vectors retain duplicate multiplicity.
            #[cfg(unix)]
            #[expect(
                clippy::single_call_fn,
                reason = "one Arrange fixture owns this data construction"
            )]
            fn publication_manifest(frame: &DependencyFrame) -> (Vec<(PathBuf, u64)>, u64) {
                let mut rows = frame
                    .files
                    .iter()
                    .map(|(relative, _, bytes)| {
                        (
                            relative.clone(),
                            u64::try_from(bytes.len()).expect("payload length"),
                        )
                    })
                    .collect::<Vec<_>>();
                rows.sort_unstable();
                let size = u64::try_from(
                    serde_json::to_vec(&rows)
                        .expect("independent manifest bytes")
                        .len(),
                )
                .expect("manifest length");
                (rows, size)
            }

            /// The same two selected contract classes in the witness package.
            #[expect(
                clippy::single_call_fn,
                reason = "one Arrange fixture owns this data construction"
            )]
            fn preparation_plan(tools: &ToolVersions) -> CoveragePlan {
                let target = TargetFunction::new(
                    FunctionId {
                        key: FunctionKey {
                            target: CargoTarget {
                                package: PackageName::parse("witness").expect("package"),
                                name: TargetName::parse("witness").expect("target"),
                                kind: TargetKind::Library,
                            },
                            module_path: ModulePath::default(),
                            owner: Owner::Free,
                            name: Identifier::parse("double").expect("function"),
                        },
                        file: RepositoryPath::parse("src/lib.rs").expect("source path"),
                        span: SourceRange::new(
                            0,
                            u32::try_from(SOURCE.len()).expect("bounded fixture source"),
                        )
                        .expect("function span"),
                    },
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("target");
                let runner = Version::parse(SUPPORTED_RUNNER).expect("runner version");
                let inventory = parse(r#"{"test-count":2,"rust-suites":{"witness":{"package-name":"witness","binary-id":"witness","binary-name":"witness","kind":"lib","status":"listed","testcases":{"tests::double::doubles_two":{"ignored":false,"filter-match":{"status":"matches"}},"proptests::double::doubles_every_small_value":{"ignored":false,"filter-match":{"status":"matches"}}}}}}"#, &runner).expect("inventory");
                let contracts = map_all(from_ref(&target), &[], &inventory).expect("contracts");
                plan_coverage(
                    from_ref(&target),
                    &contracts,
                    tools,
                    JobLimit::new(NonZeroUsize::MIN).expect("jobs"),
                    false,
                )
                .expect("plan")
            }

            const SOURCE: &str = "pub fn double(value: u64) -> u64 { value * 2 }";

            /// Every context has the same invocation axes; only private task roots vary.
            #[expect(
                clippy::single_call_fn,
                reason = "one Arrange fixture owns this data construction"
            )]
            fn preparation_execution(
                tools: &ToolVersions,
                workspace: &AbsolutePath,
                owned: &AbsolutePath,
                configuration: &BuildConfiguration,
            ) -> CoverageExecution {
                let plan = preparation_plan(tools);
                let entries = plan
                    .plan()
                    .tasks()
                    .iter()
                    .enumerate()
                    .map(|(index, task)| {
                        let root = absolute(
                            PathBuf::from(owned.to_string()).join(format!("task-{index}")),
                        );
                        let lockfile = PathBuf::from(owned.to_string()).join("Cargo.lock");
                        let context = Context::new(workspace, &root, &lockfile, configuration)
                            .expect("equal invocation axes and disjoint task root");
                        let target = TargetSpan::of(
                            absolute(PathBuf::from(workspace.to_string()).join("src/lib.rs")),
                            SOURCE,
                            task.target().id().span,
                        )
                        .expect("source span");
                        (task.id().clone(), context, target)
                    })
                    .collect();
                CoverageExecution::new(
                    ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").expect("tree"),
                    plan,
                    entries,
                )
                .expect("sealed execution")
            }
        }
        #[cfg(unix)]
        mod prepare_dependencies {
            use super::preparation_fixture::{Case, with_preparation_fixture};
            use crate::adapters::coverage::BRANCH_TOOLCHAIN;
            use std::collections::BTreeSet;
            use std::ffi::OsString;
            use std::fs::{self, DirEntry};
            use std::io::ErrorKind;
            use std::path::PathBuf;
            #[cfg(unix)]
            #[test]
            fn prepares_completed_cold_instrumented_dependencies() {
                with_preparation_fixture(|fixture, workspace| {
                    fixture.arrange_private_dependency_frame();
                    fixture.frame.files.push((
                        fixture.cache_root.join("publication.lock"),
                        true,
                        Vec::new(),
                    ));
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::Succeeded, workspace);
                    let expected_requests = vec![(fixture.expected_request.clone(), false)];

                    let prepared = fixture.execution.prepare_dependencies(
                        &compiler,
                        Some(&fixture.cache),
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_some());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(!fixture.cancellation.requested());
                    let entries = fs::read_dir(&fixture.cache_root)
                        .expect("cache root")
                        .map(|entry| entry.expect("cache entry"))
                        .collect::<Vec<_>>();
                    assert_eq!(entries.len(), 2);
                    let snapshots = entries
                        .iter()
                        .filter(|entry| entry.file_type().expect("kind").is_dir())
                        .map(DirEntry::path)
                        .collect::<Vec<_>>();
                    assert_eq!(snapshots.len(), 1);
                    let published = snapshots.first().expect("one published snapshot");
                    for (relative, expected_file, expected_bytes) in &fixture.publication.files {
                        let path = published.join(relative);
                        assert_eq!(
                            fs::symlink_metadata(&path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("published bytes"), expected_bytes);
                    }
                    for (relative, expected_directory, expected_names) in
                        &fixture.publication.directories
                    {
                        let path = published.join(relative);
                        assert_eq!(
                            fs::symlink_metadata(&path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("published entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                    let manifest_path = published.join("rti-seed-manifest.json");
                    let metadata = fs::symlink_metadata(&manifest_path).expect("manifest kind");
                    assert!(metadata.is_file());
                    assert_eq!(metadata.len(), fixture.manifest_size);
                    let mut manifest: Vec<(PathBuf, u64)> =
                        serde_json::from_slice(&fs::read(manifest_path).expect("manifest bytes"))
                            .expect("manifest rows");
                    manifest.sort_unstable();
                    assert_eq!(&manifest, &fixture.manifest_rows);
                    for (path, expected_file, expected_bytes) in &fixture.frame.files {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for (path, expected_directory, expected_names) in &fixture.frame.directories {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }

            #[cfg(unix)]
            #[test]
            fn restores_completed_warm_instrumented_dependencies() {
                with_preparation_fixture(|fixture, workspace| {
                    fixture
                        .cache
                        .for_coverage(&fixture.tools, BRANCH_TOOLCHAIN)
                        .publish(&fixture.donor)
                        .expect("warm instrumented baseline");
                    fixture.arrange_private_dependency_frame();
                    fixture.frame.files.push((
                        fixture.cache_root.join("publication.lock"),
                        true,
                        Vec::new(),
                    ));
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::Succeeded, workspace);
                    let expected_requests = vec![(fixture.expected_request.clone(), true)];

                    let prepared = fixture.execution.prepare_dependencies(
                        &compiler,
                        Some(&fixture.cache),
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_some());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(!fixture.cancellation.requested());
                    let entries = fs::read_dir(&fixture.cache_root)
                        .expect("cache root")
                        .map(|entry| entry.expect("cache entry"))
                        .collect::<Vec<_>>();
                    assert_eq!(entries.len(), 2);
                    let snapshots = entries
                        .iter()
                        .filter(|entry| entry.file_type().expect("kind").is_dir())
                        .map(DirEntry::path)
                        .collect::<Vec<_>>();
                    assert_eq!(snapshots.len(), 1);
                    let published = snapshots.first().expect("one published snapshot");
                    for (relative, expected_file, expected_bytes) in &fixture.publication.files {
                        let path = published.join(relative);
                        assert_eq!(
                            fs::symlink_metadata(&path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("published bytes"), expected_bytes);
                    }
                    for (relative, expected_directory, expected_names) in
                        &fixture.publication.directories
                    {
                        let path = published.join(relative);
                        assert_eq!(
                            fs::symlink_metadata(&path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("published entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                    let manifest_path = published.join("rti-seed-manifest.json");
                    let metadata = fs::symlink_metadata(&manifest_path).expect("manifest kind");
                    assert!(metadata.is_file());
                    assert_eq!(metadata.len(), fixture.manifest_size);
                    let mut manifest: Vec<(PathBuf, u64)> =
                        serde_json::from_slice(&fs::read(manifest_path).expect("manifest bytes"))
                            .expect("manifest rows");
                    manifest.sort_unstable();
                    assert_eq!(&manifest, &fixture.manifest_rows);
                    for (path, expected_file, expected_bytes) in &fixture.frame.files {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for (path, expected_directory, expected_names) in &fixture.frame.directories {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }

            #[cfg(unix)]
            #[test]
            fn prepares_private_instrumented_dependencies_without_persistence() {
                with_preparation_fixture(|fixture, workspace| {
                    fixture.arrange_private_dependency_frame();
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::Succeeded, workspace);
                    let expected_requests = vec![(fixture.expected_request.clone(), false)];

                    let prepared = fixture.execution.prepare_dependencies(
                        &compiler,
                        None,
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_some());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(!fixture.cancellation.requested());
                    assert_eq!(
                        fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::new()
                    );
                    for (path, expected_file, expected_bytes) in &fixture.frame.files {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for (path, expected_directory, expected_names) in &fixture.frame.directories {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }

            #[cfg(unix)]
            #[test]
            fn withholds_instrumented_preparation_without_tasks() {
                with_preparation_fixture(|fixture, workspace| {
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::Succeeded, workspace);
                    let empty_execution = fixture.empty_execution();
                    let expected_requests = Vec::new();

                    let prepared = empty_execution.prepare_dependencies(
                        &compiler,
                        Some(&fixture.cache),
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_none());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(!fixture.cancellation.requested());
                    assert_eq!(
                        fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::new()
                    );
                    assert_eq!(
                        fs::symlink_metadata(&fixture.target)
                            .expect_err("preparation target remains absent")
                            .kind(),
                        ErrorKind::NotFound
                    );
                    for (path, expected_file, expected_bytes) in &fixture.frame.files {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for (path, expected_directory, expected_names) in &fixture.frame.directories {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }

            #[cfg(unix)]
            #[test]
            fn withholds_instrumented_preparation_before_a_cancelled_child() {
                with_preparation_fixture(|fixture, workspace| {
                    fixture.cancellation.request();
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::Succeeded, workspace);
                    let expected_requests = Vec::new();

                    let prepared = fixture.execution.prepare_dependencies(
                        &compiler,
                        Some(&fixture.cache),
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_none());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(fixture.cancellation.requested());
                    assert_eq!(
                        fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::new()
                    );
                    assert_eq!(
                        fs::symlink_metadata(&fixture.target)
                            .expect_err("preparation target remains absent")
                            .kind(),
                        ErrorKind::NotFound
                    );
                    for (path, expected_file, expected_bytes) in &fixture.frame.files {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for (path, expected_directory, expected_names) in &fixture.frame.directories {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }

            #[cfg(unix)]
            #[test]
            fn withholds_instrumented_publication_after_a_failed_child() {
                with_preparation_fixture(|fixture, workspace| {
                    fixture.arrange_private_dependency_frame();
                    fixture.frame.files.push((
                        fixture.cache_root.join("publication.lock"),
                        true,
                        Vec::new(),
                    ));
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::DriverFailed, workspace);
                    let expected_requests = vec![(fixture.expected_request.clone(), false)];

                    let prepared = fixture.execution.prepare_dependencies(
                        &compiler,
                        Some(&fixture.cache),
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_none());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(!fixture.cancellation.requested());
                    assert_eq!(
                        fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::from([OsString::from("publication.lock")])
                    );
                    for (path, expected_file, expected_bytes) in &fixture.frame.files {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for (path, expected_directory, expected_names) in &fixture.frame.directories {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }

            #[cfg(unix)]
            #[test]
            fn withholds_instrumented_publication_after_spawn_refusal() {
                with_preparation_fixture(|fixture, workspace| {
                    fixture.frame.files.push((
                        fixture.cache_root.join("publication.lock"),
                        true,
                        Vec::new(),
                    ));
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::SpawnFailed, workspace);
                    let expected_requests = Vec::new();

                    let prepared = fixture.execution.prepare_dependencies(
                        &compiler,
                        Some(&fixture.cache),
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_none());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(!fixture.cancellation.requested());
                    assert_eq!(
                        fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::from([OsString::from("publication.lock")])
                    );
                    assert_eq!(
                        fs::symlink_metadata(&fixture.target)
                            .expect_err("preparation target remains absent")
                            .kind(),
                        ErrorKind::NotFound
                    );
                    for (path, expected_file, expected_bytes) in &fixture.frame.files {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for (path, expected_directory, expected_names) in &fixture.frame.directories {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }

            #[cfg(unix)]
            #[test]
            fn withholds_instrumented_preparation_when_cancelled_during_admission() {
                with_preparation_fixture(|fixture, workspace| {
                    fixture.frame.files.push((
                        fixture.cache_root.join("publication.lock"),
                        true,
                        Vec::new(),
                    ));
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::CancelDuring, workspace);
                    let expected_requests = Vec::new();

                    let prepared = fixture.execution.prepare_dependencies(
                        &compiler,
                        Some(&fixture.cache),
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_none());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(fixture.cancellation.requested());
                    assert_eq!(
                        fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::from([OsString::from("publication.lock")])
                    );
                    assert_eq!(
                        fs::symlink_metadata(&fixture.target)
                            .expect_err("preparation target remains absent")
                            .kind(),
                        ErrorKind::NotFound
                    );
                    for (path, expected_file, expected_bytes) in &fixture.frame.files {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for (path, expected_directory, expected_names) in &fixture.frame.directories {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }

            #[cfg(unix)]
            #[test]
            fn withholds_instrumented_publication_when_cancelled_after_the_child() {
                with_preparation_fixture(|fixture, workspace| {
                    fixture.arrange_private_dependency_frame();
                    fixture.frame.files.push((
                        fixture.cache_root.join("publication.lock"),
                        true,
                        Vec::new(),
                    ));
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::CancelAfter, workspace);
                    let expected_requests = vec![(fixture.expected_request.clone(), false)];

                    let prepared = fixture.execution.prepare_dependencies(
                        &compiler,
                        Some(&fixture.cache),
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_none());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(fixture.cancellation.requested());
                    assert_eq!(
                        fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::from([OsString::from("publication.lock")])
                    );
                    for (path, expected_file, expected_bytes) in &fixture.frame.files {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for (path, expected_directory, expected_names) in &fixture.frame.directories {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }

            #[cfg(unix)]
            #[test]
            fn retains_an_existing_instrumented_preparation_target() {
                with_preparation_fixture(|fixture, workspace| {
                    fs::create_dir_all(&fixture.target).expect("preexisting target");
                    fixture
                        .frame
                        .directories
                        .push((fixture.target.clone(), true, BTreeSet::new()));
                    fixture
                        .owned_frame
                        .2
                        .insert(OsString::from("coverage-build-seed"));
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::Succeeded, workspace);
                    let expected_requests = Vec::new();

                    let prepared = fixture.execution.prepare_dependencies(
                        &compiler,
                        Some(&fixture.cache),
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_none());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(!fixture.cancellation.requested());
                    assert_eq!(
                        fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::new()
                    );
                    for (path, expected_file, expected_bytes) in &fixture.frame.files {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            *expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for (path, expected_directory, expected_names) in &fixture.frame.directories {
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            *expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }

            #[cfg(unix)]
            #[test]
            fn retains_an_existing_instrumented_target_without_persistence() {
                with_preparation_fixture(|fixture, workspace| {
                    fs::create_dir_all(&fixture.target).expect("preexisting target");
                    fixture
                        .frame
                        .directories
                        .push((fixture.target.clone(), true, BTreeSet::new()));
                    fixture
                        .owned_frame
                        .2
                        .insert(OsString::from("coverage-build-seed"));
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                    let compiler = fixture.compiler(Case::Succeeded, workspace);
                    let expected_requests = Vec::new();

                    let prepared = fixture.execution.prepare_dependencies(
                        &compiler,
                        None,
                        &fixture.tools,
                        &fixture.immutable_roots,
                        &fixture.cancellation,
                    );

                    assert!(prepared.is_none());
                    assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                    assert!(!fixture.cancellation.requested());
                    assert_eq!(
                        fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::new()
                    );
                    for frame in &fixture.frame.files {
                        let path = &frame.0;
                        let expected_file = frame.1;
                        let expected_bytes = &frame.2;
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_file(),
                            expected_file
                        );
                        assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                    }
                    for frame in &fixture.frame.directories {
                        let path = &frame.0;
                        let expected_directory = frame.1;
                        let expected_names = &frame.2;
                        assert_eq!(
                            fs::symlink_metadata(path).expect("kind").is_dir(),
                            expected_directory
                        );
                        let names = fs::read_dir(path)
                            .expect("directory")
                            .map(|entry| entry.expect("frame entry").file_name())
                            .collect::<BTreeSet<_>>();
                        assert_eq!(&names, expected_names);
                    }
                });
            }
        }

        use super::super::TaskReport;
        use super::super::{
            Context, CoverageExecution, CoverageFixtureExecutor, CoverageRunner, Error,
        };
        use super::{
            absolute, configuration, context, expected_request, foreign_task, observation, plan,
            plan_with_jobs, task,
        };
        use crate::coverage::TargetSpan;
        use crate::dependency_seed::{Artifacts, fixture_unit};
        use crate::failure::FailureClass;
        use crate::git::blob::TreeSources;
        use crate::git::command::{Completion as GitCompletion, Error as GitError, Runner};
        use crate::model::repository::{AbsolutePath, MAX_PATH_BYTES, ObjectId, RepositoryPath};
        use crate::model::task::CoverageClaim;
        use crate::model::task::{
            Diagnostic, FailedExit, Task, TaskFailure, TaskId, TerminalState, Withheld,
        };
        use crate::plan::{CoveragePlan, task_root_name};
        use crate::process::{
            CancellableChildExecution, Cancellation, ChildRequest, ChildResult, Completion,
            Error as ProcessError, Executor, default_execute_cancellable,
        };
        use crate::scheduler::{RunnerFailure, TaskRunner};
        use core::fmt;
        use core::num::{NonZeroI32, NonZeroU8, NonZeroUsize};
        use std::collections::BTreeSet;
        use std::ffi::OsString;
        use std::fs;
        use std::io::ErrorKind;
        use std::path::{Path, PathBuf};
        use std::sync::{Barrier, Mutex};
        use std::thread;
        use tempfile::{TempDir, tempdir};

        pub(in crate::adapters::coverage) const COVERED: &str = r#"{"data":[{"files":[{"branches":[],"mcdc_records":[],
            "expansions":[],"filename":"/workspace/src/lib.rs",
            "segments":[[1,1,1,true,true,false]],"summary":{}}],"functions":[{
            "branches":[],"mcdc_records":[],"count":1,
            "filenames":["/workspace/src/lib.rs"],"name":"double",
            "regions":[[1,1,1,33,1,0,0,0]]}],"totals":{}}],
            "type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// The exact truthful report for the fully covered export.
        const COVERED_SUMMARY: &str = "the coverage verdict is a source-level union over 1 \
            generated function; it does not establish an individual verdict for any generated \
            function, monomorphization, or instance\n\
            every enforced coverage item in the target's span executed\n";

        /// The exact after tree all arranged sources belong to.
        fn after_tree() -> ObjectId {
            ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .expect("the after tree must parse")
        }

        /// A Git seam returning one optional captured source.
        #[derive(Debug)]
        struct Captured {
            /// The source returned for every after-tree blob read.
            source: Option<String>,
        }

        #[expect(
            clippy::missing_trait_methods,
            reason = "the source fixture intentionally retains the cancellable defaults"
        )]
        impl Runner for Captured {
            fn run(&self, arguments: &[&str]) -> Result<GitCompletion, GitError> {
                if arguments.first() == Some(&"ls-tree") {
                    return Ok(GitCompletion::Succeeded {
                        stdout: self.source.as_ref().map_or_else(String::new, |_source| {
                            let path = arguments
                                .last()
                                .and_then(|argument| argument.strip_prefix(":(top,literal)"))
                                .expect(
                                    "the exact-path listing must carry a root-relative literal path",
                                );
                            format!("100644 blob {}\t{path}\0", after_tree())
                        }),
                    });
                }
                self.source.as_ref().map_or_else(
                    || {
                        Ok(GitCompletion::Refused {
                            code: NonZeroI32::MIN,
                            stderr: "the captured source disappeared".to_owned(),
                        })
                    },
                    |source| {
                        Ok(GitCompletion::Succeeded {
                            stdout: source.clone(),
                        })
                    },
                )
            }

            fn run_with_index(
                &self,
                _index_file: &Path,
                arguments: &[&str],
            ) -> Result<GitCompletion, GitError> {
                self.run(arguments)
            }
        }

        /// A Git seam that refuses before source lookup can complete.
        #[derive(Debug)]
        struct RefusingSource;

        #[expect(
            clippy::missing_trait_methods,
            reason = "the source fixture intentionally retains the cancellable defaults"
        )]
        impl Runner for RefusingSource {
            fn run(&self, arguments: &[&str]) -> Result<GitCompletion, GitError> {
                Err(GitError::Spawn {
                    arguments: arguments
                        .iter()
                        .map(|argument| (*argument).to_owned())
                        .collect(),
                    detail: "Git source lookup unavailable".to_owned(),
                })
            }

            fn run_with_index(
                &self,
                _index_file: &Path,
                arguments: &[&str],
            ) -> Result<GitCompletion, GitError> {
                self.run(arguments)
            }
        }

        /// One concrete source carrier over the recording Git seam.
        fn snapshot(runner: &dyn Runner) -> TreeSources<'_> {
            TreeSources::new(runner, after_tree(), after_tree())
        }

        /// A thread-safe executor writing one covered export per request.
        pub(in crate::adapters::coverage) struct Concurrent {
            /// The exact export every request writes.
            export: &'static str,
            /// Every exact request received across scheduler workers.
            requests: Mutex<Vec<ChildRequest>>,
            /// Optional rendezvous proving both workers are in flight.
            overlap: Option<Barrier>,
        }

        impl fmt::Debug for Concurrent {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Concurrent")
            }
        }

        impl Concurrent {
            /// Builds a recording executor without an overlap rendezvous.
            pub(super) fn recording(export: &'static str) -> Self {
                Self {
                    export,
                    requests: Mutex::new(Vec::new()),
                    overlap: None,
                }
            }

            /// Every exact child request observed so far.
            pub(in crate::adapters::coverage) const fn requests(
                &self,
            ) -> &Mutex<Vec<ChildRequest>> {
                &self.requests
            }
        }

        impl Executor for Concurrent {
            #[expect(
                clippy::unwrap_in_result,
                reason = "the fake executor must fail immediately when its arranged report cannot be written"
            )]
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                self.requests
                    .lock()
                    .expect("the request lock must remain usable")
                    .push(request.clone());
                if let Some(overlap) = &self.overlap {
                    overlap.wait();
                }
                let report = request
                    .arguments
                    .windows(2)
                    .find(|pair| {
                        pair.first()
                            .is_some_and(|argument| argument == "--output-path")
                    })
                    .and_then(|pair| pair.get(1))
                    .expect("the report argument must exist");
                fs::write(report, self.export).expect("the coverage report must be writable");
                Ok(ChildResult {
                    completion: Completion::Succeeded,
                    observation: observation(),
                })
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// A thread-safe executor returning one exact failed child.
        struct Failing {
            /// The failed completion every request returns.
            exit: FailedExit,
            /// Every exact request received across scheduler workers.
            requests: Mutex<Vec<ChildRequest>>,
        }

        impl fmt::Debug for Failing {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Failing")
            }
        }

        impl Executor for Failing {
            #[expect(
                clippy::unwrap_in_result,
                reason = "the fake executor must fail immediately if its observation sink is poisoned"
            )]
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                self.requests
                    .lock()
                    .expect("the request lock must remain usable")
                    .push(request.clone());
                Ok(ChildResult {
                    completion: Completion::Failed { exit: self.exit },
                    observation: observation(),
                })
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// One exact input for each planned task, rooted as requested.
        fn inputs(plan: &CoveragePlan, roots: &[PathBuf]) -> Vec<(TaskId, Context, TargetSpan)> {
            plan.plan()
                .tasks()
                .iter()
                .zip(roots)
                .map(|(task, root)| {
                    let file = absolute("/workspace/src/lib.rs");
                    let target = TargetSpan::of(file, &"x".repeat(32), task.target().id().span)
                        .expect("the target span must build");
                    (task.id().clone(), context(root.clone()), target)
                })
                .collect()
        }

        /// One production-path runner over the deterministic module-level fake.
        fn fixture_runner(
            result: Result<ChildResult, ProcessError>,
            export: Option<&'static str>,
        ) -> (TempDir, CoverageRunner<CoverageFixtureExecutor>, Task) {
            let root = tempdir().expect("the temporary root must build");
            let plan = plan();
            let roots = [root.path().join("property"), root.path().join("unit")];
            let entries = inputs(&plan, &roots);
            let execution = CoverageExecution::new(after_tree(), plan, entries)
                .expect("the execution must build");
            let runner =
                CoverageRunner::new(execution, CoverageFixtureExecutor { result, export }, None);
            (root, runner, task(true))
        }

        /// One valid absolute root that leaves no room for a derived suffix.
        fn long_root() -> AbsolutePath {
            let relative = "a/".repeat(2045);
            absolute(format!("/{}", relative.trim_end_matches('/')))
        }

        /// Replays every task-runner terminal scenario in either generated
        /// order without replacing the production-shaped fixtures.
        pub(in crate::adapters::coverage) fn task_runner_scenario_matrix(reverse: bool) -> usize {
            let mut scenarios: [fn(); 7] = [
                production_runner_retains_a_successful_report,
                production_runner_translates_a_failed_child,
                production_runner_translates_a_post_child_refusal,
                production_runner_retains_a_pre_child_refusal,
                production_runner_refuses_a_task_without_execution_input,
                production_runner_retains_cancellation,
                production_runner_refuses_a_poisoned_report_lock,
            ];
            if reverse {
                scenarios.reverse();
            }
            let total = scenarios.len();
            for scenario in scenarios {
                scenario();
            }
            total
        }

        #[derive(Debug)]
        pub(in crate::adapters::coverage) struct PreparedDependencies {
            pub executor: CoverageFixtureExecutor,
            pub target: PathBuf,
            pub requests: Mutex<Vec<ChildRequest>>,
        }

        impl Executor for PreparedDependencies {
            #[expect(
                clippy::panic_in_result_fn,
                clippy::unwrap_in_result,
                reason = "the child seam checks copying before the child and writes only its private dependency"
            )]
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                let private = self
                    .target
                    .join("debug/deps/libdependency-000000000000abcd.rlib");
                assert_eq!(
                    fs::read(&private).expect("dependency before first child"),
                    b"dependency"
                );
                assert_eq!(
                    fs::symlink_metadata(
                        self.target
                            .join("debug/deps/dependency-000000000000abcd.profraw")
                    )
                    .expect_err("profiles stay excluded before child")
                    .kind(),
                    ErrorKind::NotFound
                );
                self.requests
                    .lock()
                    .expect("requests")
                    .push(request.clone());
                fs::write(private, b"private update").expect("worker write");
                self.executor.execute(request)
            }

            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        #[derive(Debug)]
        pub(in crate::adapters::coverage) struct RecordingCoverage {
            pub executor: CoverageFixtureExecutor,
            pub requests: Mutex<Vec<ChildRequest>>,
        }

        impl Executor for RecordingCoverage {
            #[expect(
                clippy::unwrap_in_result,
                reason = "the deterministic child request sink must remain readable"
            )]
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                self.requests
                    .lock()
                    .expect("requests")
                    .push(request.clone());
                self.executor.execute(request)
            }

            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        #[derive(Debug)]
        pub(in crate::adapters::coverage) struct DependencyCopyFixture {
            pub _root: TempDir,
            pub _immutable: TempDir,
            pub runner: CoverageRunner<PreparedDependencies>,
            pub task: Task,
            pub target: PathBuf,
            pub files: Vec<(PathBuf, Vec<u8>)>,
            pub directories: Vec<(PathBuf, BTreeSet<OsString>)>,
            pub expected_request: ChildRequest,
            pub expected_state: TerminalState,
            pub expected_reports: Vec<(TaskId, TaskReport)>,
        }

        /// Arranges exact fingerprint bytes and one dependency payload at a fixed root.
        fn dependency_files(donor: &Path, root: &Path, payload: &[u8]) -> Vec<(PathBuf, Vec<u8>)> {
            let fingerprint = "dependency-000000000000abcd";
            let relative_paths = [
                format!("debug/.fingerprint/{fingerprint}/lib-dependency"),
                format!("debug/.fingerprint/{fingerprint}/lib-dependency.json"),
                format!("debug/deps/{fingerprint}.d"),
            ];
            let mut files = relative_paths
                .into_iter()
                .map(|relative| {
                    let bytes = fs::read(donor.join(&relative)).expect("arranged donor bytes");
                    (root.join(relative), bytes)
                })
                .collect::<Vec<_>>();
            files.push((
                root.join("debug/deps/libdependency-000000000000abcd.rlib"),
                payload.to_vec(),
            ));
            files
        }

        /// Arranges exact directory names for the fixed dependency fixture layout.
        fn dependency_directories(
            root: &Path,
            root_names: &[&str],
            dependency_names: &[&str],
        ) -> Vec<(PathBuf, BTreeSet<OsString>)> {
            [
                ("", root_names),
                ("debug", &[".fingerprint", "deps"]),
                ("debug/.fingerprint", &["dependency-000000000000abcd"]),
                (
                    "debug/.fingerprint/dependency-000000000000abcd",
                    &["lib-dependency", "lib-dependency.json"],
                ),
                ("debug/deps", dependency_names),
            ]
            .into_iter()
            .map(|(relative, names)| {
                (
                    root.join(relative),
                    names.iter().map(OsString::from).collect(),
                )
            })
            .collect()
        }

        /// Arranges the same successful child, coverage state and report for both fixtures.
        fn successful_coverage(
            context: &Context,
            task: &Task,
        ) -> (ChildRequest, TerminalState, Vec<(TaskId, TaskReport)>) {
            let request = expected_request(context, "tests::double::doubles_two");
            let state = TerminalState::Passed {
                observation: observation()
                    .with_coverage_claim(CoverageClaim::source_level_union(NonZeroUsize::MIN)),
            };
            let reports = vec![(
                task.id().clone(),
                TaskReport::new(
                    request.rendered(),
                    context.report_path(),
                    COVERED_SUMMARY.to_owned(),
                ),
            )];
            (request, state, reports)
        }

        /// Arranges a dependency donor and exact expected copy/report effects.
        pub(in crate::adapters::coverage) fn dependency_copy_fixture() -> DependencyCopyFixture {
            let result = Ok(ChildResult {
                completion: Completion::Succeeded,
                observation: observation(),
            });
            let (root, mut runner, task) = fixture_runner(result, Some(COVERED));
            let donor = root.path().join("donor");
            let immutable = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
            fs::write(
                donor.join("debug/deps/dependency-000000000000abcd.profraw"),
                b"old profile",
            )
            .expect("old profile");
            runner.dependencies = Some(Artifacts::new(
                donor.clone(),
                root.path().to_path_buf(),
                vec![immutable.path().to_path_buf()],
            ));
            let context = &runner.execution.input(task.id()).expect("input").0;
            let target = context.target_directory();
            let (expected_request, expected_state, expected_reports) =
                successful_coverage(context, &task);
            let mut files = dependency_files(&donor, &donor, b"dependency");
            files.extend(dependency_files(&donor, &target, b"private update"));
            files.extend([
                (
                    donor.join("debug/deps/dependency-000000000000abcd.profraw"),
                    b"old profile".to_vec(),
                ),
                (
                    target.join("CACHEDIR.TAG"),
                    b"Signature: 8a477f597d28d172789f06886806bc55\n".to_vec(),
                ),
                (
                    immutable.path().join("lib.rs"),
                    b"pub fn value() -> u8 { 7 }".to_vec(),
                ),
                (context.report_path(), COVERED.as_bytes().to_vec()),
            ]);
            let mut directories = dependency_directories(
                &donor,
                &["debug"],
                &[
                    "dependency-000000000000abcd.d",
                    "libdependency-000000000000abcd.rlib",
                    "dependency-000000000000abcd.profraw",
                ],
            );
            directories.extend(dependency_directories(
                &target,
                &["CACHEDIR.TAG", "debug"],
                &[
                    "dependency-000000000000abcd.d",
                    "libdependency-000000000000abcd.rlib",
                ],
            ));
            directories.extend([
                (
                    root.path().to_path_buf(),
                    BTreeSet::from([OsString::from("donor"), OsString::from("property")]),
                ),
                (
                    context.task_root.clone(),
                    BTreeSet::from([OsString::from("target"), OsString::from("report")]),
                ),
                (
                    context.report_directory(),
                    BTreeSet::from([OsString::from("coverage.json")]),
                ),
                (
                    immutable.path().to_path_buf(),
                    BTreeSet::from([OsString::from("lib.rs")]),
                ),
            ]);
            let prepared = CoverageRunner {
                execution: runner.execution,
                executor: PreparedDependencies {
                    executor: runner.executor,
                    target: target.clone(),
                    requests: Mutex::new(Vec::new()),
                },
                dependencies: runner.dependencies,
                reports: runner.reports,
            };
            DependencyCopyFixture {
                _root: root,
                _immutable: immutable,
                runner: prepared,
                task,
                target,
                files,
                directories,
                expected_request,
                expected_state,
                expected_reports,
            }
        }

        #[derive(Debug)]
        pub(in crate::adapters::coverage) struct FallbackFixture {
            pub root: TempDir,
            pub runner: CoverageRunner<RecordingCoverage>,
            pub task: Task,
            pub task_root: PathBuf,
            pub target: PathBuf,
            pub report: PathBuf,
            pub expected_request: ChildRequest,
            pub expected_state: TerminalState,
            pub expected_reports: Vec<(TaskId, TaskReport)>,
        }

        /// Configures the same cold child for cancellation, refusal and fallback leaves.
        pub(in crate::adapters::coverage) fn fallback_fixture() -> FallbackFixture {
            let result = Ok(ChildResult {
                completion: Completion::Succeeded,
                observation: observation(),
            });
            let (root, mut runner, task) = fixture_runner(result, Some(COVERED));
            runner.dependencies = Some(Artifacts::new(
                root.path().join("missing"),
                root.path().to_path_buf(),
                Vec::new(),
            ));
            let context = &runner.execution.input(task.id()).expect("input").0;
            let target = context.target_directory();
            let task_root = context.task_root.clone();
            let report = context.report_path();
            let (expected_request, expected_state, expected_reports) =
                successful_coverage(context, &task);
            let recording = CoverageRunner {
                execution: runner.execution,
                executor: RecordingCoverage {
                    executor: runner.executor,
                    requests: Mutex::new(Vec::new()),
                },
                dependencies: runner.dependencies,
                reports: runner.reports,
            };
            FallbackFixture {
                root,
                runner: recording,
                task,
                task_root,
                target,
                report,
                expected_request,
                expected_state,
                expected_reports,
            }
        }

        #[test]
        fn production_runner_retains_a_successful_report() {
            let result = Ok(ChildResult {
                completion: Completion::Succeeded,
                observation: observation(),
            });
            let (_root, runner, task) = fixture_runner(result, Some(COVERED));

            let state = TaskRunner::run(&runner, &task, &Cancellation::new())
                .expect("the covered task must finish");

            assert!(state.is_passed());
            assert_eq!(
                runner
                    .reports()
                    .expect("the reports must remain readable")
                    .len(),
                1
            );
        }

        #[test]
        fn production_runner_translates_a_failed_child() {
            let exit = FailedExit::Code {
                code: NonZeroU8::MIN,
            };
            let result = Ok(ChildResult {
                completion: Completion::Failed { exit },
                observation: observation(),
            });
            let (_root, runner, task) = fixture_runner(result, None);
            let expected = TerminalState::Failed {
                observation: observation(),
                failure: TaskFailure::ChildExit { exit },
            };

            let state = TaskRunner::run(&runner, &task, &Cancellation::new())
                .expect("the completed child must become a terminal state");

            assert_eq!(state, expected);
        }

        #[test]
        fn production_runner_translates_a_post_child_refusal() {
            let result = Ok(ChildResult {
                completion: Completion::Succeeded,
                observation: observation(),
            });
            let (_root, runner, task) = fixture_runner(result, Some("{}"));
            let expected = TerminalState::Failed {
                observation: observation(),
                failure: TaskFailure::RunnerFailure {
                    class: FailureClass::Tooling,
                    detail: Diagnostic::bounded(
                        "the coverage export did not match the proven schema: missing field `data` at line 1 column 2",
                    ),
                },
            };

            let state = TaskRunner::run(&runner, &task, &Cancellation::new())
                .expect("the post-child refusal must become a terminal state");

            assert_eq!(state, expected);
        }

        #[test]
        fn production_runner_retains_a_pre_child_refusal() {
            let source = ProcessError::Spawn {
                command: "cargo llvm-cov".to_owned(),
                detail: "missing".to_owned(),
            };
            let (_root, runner, task) = fixture_runner(Err(source), None);
            let expected = RunnerFailure::new(
                FailureClass::Tooling,
                "cargo llvm-cov could not run: missing",
            );

            let result = TaskRunner::run(&runner, &task, &Cancellation::new());

            assert_eq!(result, Err(expected));
        }

        #[test]
        fn production_runner_refuses_a_task_without_execution_input() {
            let child = Ok(ChildResult {
                completion: Completion::Succeeded,
                observation: observation(),
            });
            let (_root, runner, _task) = fixture_runner(child, Some(COVERED));
            let expected = RunnerFailure::new(
                FailureClass::Internal,
                "a coverage task owns no execution input",
            );

            let outcome = TaskRunner::run(&runner, &foreign_task(), &Cancellation::new());

            assert_eq!(outcome, Err(expected));
        }

        #[test]
        fn production_runner_retains_cancellation() {
            let result = Ok(ChildResult {
                completion: Completion::Succeeded,
                observation: observation(),
            });
            let (_root, runner, task) = fixture_runner(result, Some(COVERED));
            let cancellation = Cancellation::new();
            cancellation.request();

            let state = TaskRunner::run(&runner, &task, &cancellation)
                .expect("cancellation must become a withheld terminal state");

            assert_eq!(
                state,
                TerminalState::Withheld {
                    reason: Withheld::Cancelled,
                }
            );
        }

        #[expect(
            clippy::panic,
            reason = "the test must poison the report lock to exercise the task-runner refusal"
        )]
        #[test]
        fn production_runner_refuses_a_poisoned_report_lock() {
            let child = Ok(ChildResult {
                completion: Completion::Succeeded,
                observation: observation(),
            });
            let (_root, runner, task) = fixture_runner(child, Some(COVERED));
            thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let _guard = runner
                            .reports
                            .lock()
                            .expect("the report lock must begin usable");
                        panic!("poison the report lock");
                    })
                    .join()
                    .expect_err("the arranged worker must panic");
            });
            let expected = RunnerFailure::new(
                FailureClass::Internal,
                "the coverage report lock was poisoned",
            );

            let result = TaskRunner::run(&runner, &task, &Cancellation::new());

            assert_eq!(result, Err(expected));
        }

        #[test]
        fn pairs_every_task_with_one_disjoint_input() {
            let root = tempdir().expect("the temporary root must build");
            let plan = plan();
            let roots = [root.path().join("property"), root.path().join("unit")];
            let task_ids: Vec<_> = plan
                .plan()
                .tasks()
                .iter()
                .map(|task| task.id().clone())
                .collect();
            let entries = inputs(&plan, &roots);

            let execution = CoverageExecution::new(after_tree(), plan, entries)
                .expect("disjoint planned inputs must build");

            assert_eq!(execution.after_tree(), after_tree());
            assert_eq!(execution.plan().plan().len(), 2);
            assert!(
                task_ids.iter().all(|task| execution.input(task).is_some()),
                "every planned task must retain its exact input"
            );
        }

        #[test]
        fn refuses_a_missing_execution_input() {
            let root = tempdir().expect("the temporary root must build");
            let plan = plan();
            let roots = [root.path().join("property"), root.path().join("unit")];
            let mut entries = inputs(&plan, &roots);
            entries
                .pop()
                .expect("the fixture must start with two inputs");
            let expected = Error::InvalidTopology {
                detail: "the execution inputs do not match the coverage plan",
            };

            let result = CoverageExecution::new(after_tree(), plan, entries);

            assert_eq!(result, Err(expected));
        }

        #[test]
        fn refuses_a_duplicate_execution_identity() {
            let root = tempdir().expect("the temporary root must build");
            let plan = plan();
            let roots = [root.path().join("property"), root.path().join("unit")];
            let mut entries = inputs(&plan, &roots);
            let duplicate = entries
                .first()
                .expect("the first input must exist")
                .0
                .clone();
            entries.get_mut(1).expect("the second input must exist").0 = duplicate;
            let expected = Error::InvalidTopology {
                detail: "the execution inputs do not match the coverage plan",
            };

            let result = CoverageExecution::new(after_tree(), plan, entries);

            assert_eq!(result, Err(expected));
        }

        mod from_snapshot {
            use super::{
                Captured, CoverageExecution, Error, FailureClass, MAX_PATH_BYTES, PathBuf,
                RefusingSource, RepositoryPath, TargetSpan, absolute, configuration, long_root,
                plan, snapshot, task_root_name, tempdir,
            };
            use core::error::Error as _;

            #[test]
            fn derives_every_input_from_one_captured_after_snapshot() {
                let owned_root = tempdir().expect("the owned root must build");
                let owned = absolute(owned_root.path());
                let workspace = absolute("/workspace");
                let source = "x".repeat(32);
                let git = Captured {
                    source: Some(source.clone()),
                };
                let captured = snapshot(&git);
                let plan = plan();

                let execution = CoverageExecution::from_snapshot(
                    plan,
                    &captured,
                    &workspace,
                    &owned,
                    &configuration(),
                )
                .expect("captured sources must become isolated inputs");

                assert_eq!(execution.after_tree(), captured.after_tree());
                for task in execution.plan().plan().tasks() {
                    let (context, target) = execution
                        .input(task.id())
                        .expect("every planned task must retain one input");
                    let expected_target = TargetSpan::of(
                        absolute("/workspace/src/lib.rs"),
                        &source,
                        task.target().id().span,
                    )
                    .expect("the expected target must build");
                    let expected_root =
                        PathBuf::from(format!("{owned}/{}", task_root_name(task.id())));
                    assert_eq!(target, &expected_target);
                    assert_eq!(context.task_root, expected_root);
                }
            }

            #[test]
            fn refuses_a_target_absent_from_the_captured_after_snapshot() {
                let owned = absolute("/owned");
                let workspace = absolute("/workspace");
                let path = RepositoryPath::parse("src/lib.rs").expect("the path must parse");
                let expected = Error::CapturedSource { path };
                let git = Captured { source: None };
                let captured = snapshot(&git);

                let error = CoverageExecution::from_snapshot(
                    plan(),
                    &captured,
                    &workspace,
                    &owned,
                    &configuration(),
                )
                .expect_err("an absent captured target must refuse execution");

                assert_eq!(error, expected);
            }

            #[test]
            fn retains_an_operational_captured_source_refusal() {
                let owned = absolute("/owned");
                let workspace = absolute("/workspace");
                let refusing = RefusingSource;
                let captured = snapshot(&refusing);

                let error = CoverageExecution::from_snapshot(
                    plan(),
                    &captured,
                    &workspace,
                    &owned,
                    &configuration(),
                )
                .expect_err("an operational source refusal must not become absence");

                assert_eq!(error.class(), FailureClass::Tooling);
                assert!(error.to_string().contains("Git source lookup unavailable"));
                assert!(error.source().is_some());
                assert!(matches!(error, Error::CapturedSourceRead { .. }));
            }

            #[test]
            fn refuses_a_workspace_root_too_long_for_the_target_path() {
                let workspace = long_root();
                let owned = absolute("/owned");
                let git = Captured {
                    source: Some("x".repeat(32)),
                };
                let captured = snapshot(&git);
                let path = format!("{workspace}/src/lib.rs");
                let expected = Error::InputPath {
                    detail: format!(
                        "path is {} bytes, above the {MAX_PATH_BYTES}-byte limit",
                        path.len().wrapping_sub(1)
                    ),
                    path,
                };

                let result = CoverageExecution::from_snapshot(
                    plan(),
                    &captured,
                    &workspace,
                    &owned,
                    &configuration(),
                );

                assert_eq!(result, Err(expected));
            }

            #[test]
            fn refuses_an_owned_root_too_long_for_the_task_path() {
                let workspace = absolute("/workspace");
                let owned = long_root();
                let git = Captured {
                    source: Some("x".repeat(32)),
                };
                let captured = snapshot(&git);
                let task = plan()
                    .plan()
                    .tasks()
                    .first()
                    .expect("the plan must contain a task")
                    .clone();
                let path = format!("{owned}/{}", task_root_name(task.id()));
                let expected = Error::InputPath {
                    detail: format!(
                        "path is {} bytes, above the {MAX_PATH_BYTES}-byte limit",
                        path.len().wrapping_sub(1)
                    ),
                    path,
                };

                let result = CoverageExecution::from_snapshot(
                    plan(),
                    &captured,
                    &workspace,
                    &owned,
                    &configuration(),
                );

                assert_eq!(result, Err(expected));
            }

            #[test]
            fn refuses_an_owned_root_inside_the_workspace() {
                let workspace = absolute("/workspace");
                let git = Captured {
                    source: Some("x".repeat(32)),
                };
                let captured = snapshot(&git);
                let expected = Error::InvalidTopology {
                    detail: "the task root lies inside the repository",
                };

                let result = CoverageExecution::from_snapshot(
                    plan(),
                    &captured,
                    &workspace,
                    &workspace,
                    &configuration(),
                );

                assert_eq!(result, Err(expected));
            }

            #[test]
            fn refuses_a_target_span_outside_its_captured_bytes() {
                let owned = absolute("/owned");
                let workspace = absolute("/workspace");
                let git = Captured {
                    source: Some("x".to_owned()),
                };
                let captured = snapshot(&git);

                let error = CoverageExecution::from_snapshot(
                    plan(),
                    &captured,
                    &workspace,
                    &owned,
                    &configuration(),
                )
                .expect_err("a stale target span must refuse execution");

                assert!(matches!(error, Error::TargetSpan { .. }));
            }
        }

        #[test]
        fn refuses_a_shared_artifact_root_before_execution() {
            let root = tempdir().expect("the temporary root must build");
            let plan = plan();
            let shared = root.path().join("shared");
            let entries = inputs(&plan, &[shared.clone(), shared]);
            let expected = Error::InvalidTopology {
                detail: "two coverage tasks share an artifact root",
            };

            let error = CoverageExecution::new(after_tree(), plan, entries)
                .expect_err("shared artifacts must fail before execution");

            assert_eq!(error, expected);
        }

        #[test]
        fn starts_with_no_task_reports() {
            let root = tempdir().expect("the temporary root must build");
            let plan = plan();
            let roots = [root.path().join("property"), root.path().join("unit")];
            let entries = inputs(&plan, &roots);
            let execution =
                CoverageExecution::new(after_tree(), plan, entries).expect("execution must build");
            let runner = CoverageRunner::new(execution, (), None);

            let reports = runner.reports().expect("the reports must remain readable");

            assert_eq!(runner.execution.plan().plan().len(), 2);
            assert_eq!(runner.executor, ());
            assert!(reports.is_empty());
        }

        #[test]
        fn schedules_every_task_without_losing_its_report_or_observation() {
            let root = tempdir().expect("the temporary root must build");
            let plan = plan();
            let roots = [root.path().join("property"), root.path().join("unit")];
            let entries = inputs(&plan, &roots);
            let execution =
                CoverageExecution::new(after_tree(), plan, entries).expect("execution must build");
            let runner = CoverageRunner::new(execution, Concurrent::recording(COVERED), None);

            let outcomes = runner.run_all();
            let reports = runner.reports().expect("the reports must remain readable");
            let expected_reports: BTreeSet<_> = runner
                .executor
                .requests()
                .lock()
                .expect("the request lock must remain readable")
                .iter()
                .map(|request| {
                    let path = request
                        .arguments
                        .windows(2)
                        .find(|pair| {
                            pair.first()
                                .is_some_and(|argument| argument == "--output-path")
                        })
                        .and_then(|pair| pair.get(1))
                        .expect("the report argument must exist");
                    (
                        request.rendered(),
                        PathBuf::from(path),
                        COVERED_SUMMARY.to_owned(),
                    )
                })
                .collect();
            let actual_reports: BTreeSet<_> = reports
                .iter()
                .map(|(_task, report)| {
                    (
                        report.command().to_owned(),
                        report.path().to_path_buf(),
                        report.summary().to_owned(),
                    )
                })
                .collect();

            assert_eq!(outcomes.len(), 2);
            assert!(outcomes.iter().all(|outcome| outcome.state.is_passed()));
            assert!(
                outcomes
                    .iter()
                    .all(|outcome| outcome.state.terminal_coverage_claim().is_some()),
                "every passing coverage observation must retain its claim"
            );
            assert_eq!(reports.len(), 2);
            assert_eq!(actual_reports, expected_reports);
        }

        #[test]
        fn translates_a_failed_child_without_losing_its_exit_or_observation() {
            let root = tempdir().expect("the temporary root must build");
            let plan = plan();
            let roots = [root.path().join("property"), root.path().join("unit")];
            let entries = inputs(&plan, &roots);
            let execution =
                CoverageExecution::new(after_tree(), plan, entries).expect("execution must build");
            let exit = FailedExit::Code {
                code: NonZeroU8::MIN,
            };
            let runner = CoverageRunner::new(
                execution,
                Failing {
                    exit,
                    requests: Mutex::new(Vec::new()),
                },
                None,
            );
            let task = task(true);
            let context = &runner
                .execution
                .input(task.id())
                .expect("the unit task input must exist")
                .0;
            let request = expected_request(context, "tests::double::doubles_two");
            let expected = TerminalState::Failed {
                observation: observation(),
                failure: TaskFailure::ChildExit { exit },
            };

            let state = TaskRunner::run(&runner, &task, &Cancellation::new())
                .expect("a completed child failure must produce a terminal state");

            assert_eq!(state, expected);
            assert_eq!(
                runner
                    .executor
                    .requests
                    .lock()
                    .expect("the request lock must remain readable")
                    .as_slice(),
                [request]
            );
            assert_eq!(
                runner.reports().expect("the reports must remain readable"),
                []
            );
        }

        #[test]
        fn translates_a_post_child_refusal_without_losing_its_observation() {
            let root = tempdir().expect("the temporary root must build");
            let plan = plan();
            let roots = [root.path().join("property"), root.path().join("unit")];
            let entries = inputs(&plan, &roots);
            let execution =
                CoverageExecution::new(after_tree(), plan, entries).expect("execution must build");
            let runner = CoverageRunner::new(execution, Concurrent::recording("{}"), None);
            let task = task(true);
            let context = &runner
                .execution
                .input(task.id())
                .expect("the unit task input must exist")
                .0;
            let request = expected_request(context, "tests::double::doubles_two");
            let detail = "the coverage export did not match the proven schema: missing field \
                `data` at line 1 column 2";
            let expected = TerminalState::Failed {
                observation: observation(),
                failure: TaskFailure::RunnerFailure {
                    class: FailureClass::Tooling,
                    detail: Diagnostic::bounded(detail),
                },
            };

            let state = TaskRunner::run(&runner, &task, &Cancellation::new())
                .expect("a post-child refusal must produce a terminal state");

            assert_eq!(state, expected);
            assert_eq!(
                runner
                    .executor
                    .requests()
                    .lock()
                    .expect("the request lock must remain readable")
                    .as_slice(),
                [request]
            );
            assert_eq!(
                runner.reports().expect("the reports must remain readable"),
                []
            );
        }

        #[test]
        fn overlaps_two_tasks_without_losing_canonical_evidence() {
            let root = tempdir().expect("the temporary root must build");
            let jobs = NonZeroUsize::new(2).expect("two jobs must be valid");
            let plan = plan_with_jobs(jobs);
            let expected: Vec<_> = plan
                .plan()
                .tasks()
                .iter()
                .map(|task| task.id().clone())
                .collect();
            let roots = [root.path().join("property"), root.path().join("unit")];
            let entries = inputs(&plan, &roots);
            let execution =
                CoverageExecution::new(after_tree(), plan, entries).expect("execution must build");
            let runner = CoverageRunner::new(
                execution,
                Concurrent {
                    export: COVERED,
                    requests: Mutex::new(Vec::new()),
                    overlap: Some(Barrier::new(2)),
                },
                None,
            );

            let outcomes = runner.run_all();

            let reports = runner.reports().expect("the reports must remain readable");
            let outcome_ids: Vec<_> = outcomes
                .iter()
                .map(|outcome| outcome.task.id().clone())
                .collect();
            let report_ids: Vec<_> = reports.iter().map(|(task, _report)| task.clone()).collect();
            let (request_count, targets) = {
                let requests = runner
                    .executor
                    .requests()
                    .lock()
                    .expect("the request lock must remain readable");
                let targets: BTreeSet<_> = requests
                    .iter()
                    .filter_map(|request| {
                        request
                            .environment
                            .iter()
                            .find(|(name, _value)| name == "CARGO_TARGET_DIR")
                            .map(|(_name, value)| value.clone())
                    })
                    .collect();
                (requests.len(), targets)
            };
            let report_paths: BTreeSet<_> = reports
                .iter()
                .map(|(_task, report)| report.path().to_path_buf())
                .collect();

            assert_eq!(outcome_ids, expected);
            assert_eq!(report_ids, expected);
            assert_eq!(request_count, 2);
            assert_eq!(targets.len(), 2);
            assert_eq!(report_paths.len(), 2);
        }

        /// The `after_tree` contract.
        mod after_tree {
            use super::super::coverage_execution;
            use crate::model::repository::ObjectId;

            #[test]
            fn returns_the_exact_captured_tree() {
                let expected = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                    .expect("the object ID must parse");
                let execution = coverage_execution(expected);

                let after_tree = execution.after_tree();

                assert_eq!(after_tree, expected);
            }
        }

        /// The `plan` contract.
        mod plan {
            use super::super::{coverage_execution_with_plan, plan};
            use crate::model::repository::ObjectId;

            #[test]
            fn returns_the_exact_sealed_plan() {
                let after_tree = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                    .expect("the object ID must parse");
                let execution = coverage_execution_with_plan(after_tree, plan());
                let expected = plan();

                let plan = execution.plan();

                assert_eq!(plan, &expected);
            }
        }

        pub(in crate::adapters::coverage) mod input {
            use super::super::{coverage_execution, foreign_task};
            use crate::model::repository::ObjectId;
            use crate::model::task::TaskId;

            /// Exercises the present and absent lookup cases in the requested order.
            pub(in crate::adapters::coverage) fn scenario_matrix(reverse: bool) -> usize {
                let after_tree = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                    .expect("the after tree must parse");
                let execution = coverage_execution(after_tree);
                let present = execution
                    .plan()
                    .plan()
                    .tasks()
                    .first()
                    .expect("the plan must contain a task")
                    .id()
                    .clone();
                let absent = foreign_task().id().clone();
                let mut scenarios: [(TaskId, bool); 2] = [(present, true), (absent, false)];
                if reverse {
                    scenarios.reverse();
                }
                let count = scenarios.len();
                for (id, expected) in scenarios {
                    assert_eq!(execution.input(&id).is_some(), expected);
                }
                count
            }

            #[test]
            fn returns_only_the_planned_input() {
                assert_eq!(scenario_matrix(false), 2);
            }
        }
    }

    mod class_tests {
        use super::super::{Error, class_tests};
        use super::{mutation_task, task, test_task};
        use crate::model::contract::TestId;

        #[test]
        fn selects_the_unit_class_of_a_unit_task() {
            let unit = task(true);

            let selected = class_tests(&unit).expect("a coverage task selects one class");

            let names: Vec<String> = selected.into_iter().map(TestId::to_string).collect();

            assert_eq!(names, vec!["alpha::tests::double::doubles_two".to_owned()]);
        }

        #[test]
        fn selects_the_property_class_of_a_property_task() {
            let property = task(false);

            let selected = class_tests(&property).expect("a coverage task selects one class");

            let names: Vec<String> = selected.into_iter().map(TestId::to_string).collect();

            assert_eq!(names, vec!["alpha::proptests::double::holds".to_owned()]);
        }

        #[test]
        fn refuses_a_unit_mutation_task() {
            let mutation = mutation_task(true);

            let result = class_tests(&mutation);

            assert_eq!(result, Err(Error::ForeignScope { mode: "mutation" }));
        }

        #[test]
        fn refuses_a_property_mutation_task() {
            let mutation = mutation_task(false);

            let result = class_tests(&mutation);

            assert_eq!(result, Err(Error::ForeignScope { mode: "mutation" }));
        }

        #[test]
        fn refuses_a_unit_test_task() {
            let default = test_task(false);

            let result = class_tests(&default);

            assert_eq!(result, Err(Error::ForeignScope { mode: "test" }));
        }

        #[test]
        fn refuses_a_combined_test_task() {
            let default = test_task(true);

            let result = class_tests(&default);

            assert_eq!(result, Err(Error::ForeignScope { mode: "test" }));
        }
    }
}

#[cfg(test)]
/// Generated coverage-command contracts grouped by production function.
#[expect(
    clippy::expect_used,
    reason = "property tests fail by panicking; the harness reports the message"
)]
mod proptests {
    mod class_tests {
        use super::super::class_tests;
        use super::super::tests::{mutation_task, task, test_task};
        use crate::adapters::coverage::Error;
        use crate::model::contract::TestId;
        use proptest::prelude::{Just, prop_assert_eq, prop_oneof, proptest};

        #[derive(Debug, Clone, Copy)]
        enum Scope {
            CoverageUnit,
            CoverageProperty,
            TestUnit,
            TestUnitAndProperty,
            MutationUnit,
            MutationProperty,
        }

        proptest! {
            #[test]
            fn classifies_every_task_scope(scope in prop_oneof![
                Just(Scope::CoverageUnit),
                Just(Scope::CoverageProperty),
                Just(Scope::TestUnit),
                Just(Scope::TestUnitAndProperty),
                Just(Scope::MutationUnit),
                Just(Scope::MutationProperty),
            ]) {
                let task = match scope {
                    Scope::CoverageUnit => task(true),
                    Scope::CoverageProperty => task(false),
                    Scope::TestUnit => test_task(false),
                    Scope::TestUnitAndProperty => test_task(true),
                    Scope::MutationUnit => mutation_task(true),
                    Scope::MutationProperty => mutation_task(false),
                };
                let expected = match scope {
                    Scope::CoverageUnit => {
                        Ok(vec!["alpha::tests::double::doubles_two".to_owned()])
                    }
                    Scope::CoverageProperty => {
                        Ok(vec!["alpha::proptests::double::holds".to_owned()])
                    }
                    Scope::TestUnit | Scope::TestUnitAndProperty => {
                        Err(Error::ForeignScope { mode: "test" })
                    }
                    Scope::MutationUnit | Scope::MutationProperty => {
                        Err(Error::ForeignScope { mode: "mutation" })
                    }
                };

                let result = class_tests(&task).map(|tests| {
                    tests.into_iter().map(TestId::to_string).collect::<Vec<_>>()
                });

                prop_assert_eq!(result, expected);
            }
        }
    }

    pub(super) mod coverage_execution {
        #[cfg(unix)]
        mod prepare_dependencies {
            use crate::adapters::coverage::BRANCH_TOOLCHAIN;
            use crate::adapters::coverage::tests::coverage_execution::preparation_fixture::{
                Case, with_preparation_fixture,
            };
            use proptest::prelude::*;
            use std::collections::BTreeSet;
            use std::ffi::OsString;
            use std::fs::{self, DirEntry};
            use std::io::ErrorKind;
            use std::path::PathBuf;
            // Each fixed-case independent property leaf retains cap4.
            #[cfg(unix)]
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn preserves_prepares_completed_cold_instrumented_dependencies(_fixed in Just(())) {
                    with_preparation_fixture(|fixture, workspace| {
                        fixture.arrange_private_dependency_frame();
                        fixture.frame.files.push((
                            fixture.cache_root.join("publication.lock"),
                            true,
                            Vec::new(),
                        ));
                        fixture.frame.directories.push(fixture.owned_frame.clone());
                        let compiler = fixture.compiler(Case::Succeeded, workspace);
                        let expected_requests = vec![(fixture.expected_request.clone(), false)];

                        let prepared = fixture.execution.prepare_dependencies(
                            &compiler,
                            Some(&fixture.cache),
                            &fixture.tools,
                            &fixture.immutable_roots,
                            &fixture.cancellation,
                        );

                        prop_assert!(prepared.is_some());
                        prop_assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                        prop_assert!(!fixture.cancellation.requested());
                        let entries = fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry"))
                            .collect::<Vec<_>>();
                        prop_assert_eq!(entries.len(), 2);
                        let snapshots = entries
                            .iter()
                            .filter(|entry| entry.file_type().expect("kind").is_dir())
                            .map(DirEntry::path)
                            .collect::<Vec<_>>();
                        prop_assert_eq!(snapshots.len(), 1);
                        let published = snapshots.first().expect("one published snapshot");
                        for (relative, expected_file, expected_bytes) in &fixture.publication.files {
                            let path = published.join(relative);
                            prop_assert_eq!(
                                fs::symlink_metadata(&path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("published bytes"), expected_bytes);
                        }
                        for (relative, expected_directory, expected_names) in &fixture.publication.directories {
                            let path = published.join(relative);
                            prop_assert_eq!(
                                fs::symlink_metadata(&path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("published entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        let manifest_path = published.join("rti-seed-manifest.json");
                        let metadata = fs::symlink_metadata(&manifest_path).expect("manifest kind");
                        prop_assert!(metadata.is_file());
                        prop_assert_eq!(metadata.len(), fixture.manifest_size);
                        let mut manifest: Vec<(PathBuf, u64)> =
                            serde_json::from_slice(&fs::read(manifest_path).expect("manifest bytes"))
                                .expect("manifest rows");
                        manifest.sort_unstable();
                        prop_assert_eq!(&manifest, &fixture.manifest_rows);
                        for (path, expected_file, expected_bytes) in &fixture.frame.files {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                        }
                        for (path, expected_directory, expected_names) in &fixture.frame.directories {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("frame entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        Ok(())
                    })?;
                }
                #[test]
                fn preserves_restores_completed_warm_instrumented_dependencies(_fixed in Just(())) {
                    with_preparation_fixture(|fixture, workspace| {
                        fixture
                            .cache
                            .for_coverage(&fixture.tools, BRANCH_TOOLCHAIN)
                            .publish(&fixture.donor)
                            .expect("warm instrumented baseline");
                        fixture.arrange_private_dependency_frame();
                        fixture.frame.files.push((
                            fixture.cache_root.join("publication.lock"),
                            true,
                            Vec::new(),
                        ));
                        fixture.frame.directories.push(fixture.owned_frame.clone());
                        let compiler = fixture.compiler(Case::Succeeded, workspace);
                        let expected_requests = vec![(fixture.expected_request.clone(), true)];

                        let prepared = fixture.execution.prepare_dependencies(
                            &compiler,
                            Some(&fixture.cache),
                            &fixture.tools,
                            &fixture.immutable_roots,
                            &fixture.cancellation,
                        );

                        prop_assert!(prepared.is_some());
                        prop_assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                        prop_assert!(!fixture.cancellation.requested());
                        let entries = fs::read_dir(&fixture.cache_root)
                            .expect("cache root")
                            .map(|entry| entry.expect("cache entry"))
                            .collect::<Vec<_>>();
                        prop_assert_eq!(entries.len(), 2);
                        let snapshots = entries
                            .iter()
                            .filter(|entry| entry.file_type().expect("kind").is_dir())
                            .map(DirEntry::path)
                            .collect::<Vec<_>>();
                        prop_assert_eq!(snapshots.len(), 1);
                        let published = snapshots.first().expect("one published snapshot");
                        for (relative, expected_file, expected_bytes) in &fixture.publication.files {
                            let path = published.join(relative);
                            prop_assert_eq!(
                                fs::symlink_metadata(&path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("published bytes"), expected_bytes);
                        }
                        for (relative, expected_directory, expected_names) in &fixture.publication.directories {
                            let path = published.join(relative);
                            prop_assert_eq!(
                                fs::symlink_metadata(&path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("published entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        let manifest_path = published.join("rti-seed-manifest.json");
                        let metadata = fs::symlink_metadata(&manifest_path).expect("manifest kind");
                        prop_assert!(metadata.is_file());
                        prop_assert_eq!(metadata.len(), fixture.manifest_size);
                        let mut manifest: Vec<(PathBuf, u64)> =
                            serde_json::from_slice(&fs::read(manifest_path).expect("manifest bytes"))
                                .expect("manifest rows");
                        manifest.sort_unstable();
                        prop_assert_eq!(&manifest, &fixture.manifest_rows);
                        for (path, expected_file, expected_bytes) in &fixture.frame.files {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                        }
                        for (path, expected_directory, expected_names) in &fixture.frame.directories {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("frame entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        Ok(())
                    })?;
                }
                #[test]
                fn preserves_prepares_private_instrumented_dependencies_without_persistence(_fixed in Just(())) {
                    with_preparation_fixture(|fixture, workspace| {
                        fixture.arrange_private_dependency_frame();
                    fixture.frame.directories.push(fixture.owned_frame.clone());
                        let compiler = fixture.compiler(Case::Succeeded, workspace);
                        let expected_requests = vec![(fixture.expected_request.clone(), false)];

                        let prepared = fixture.execution.prepare_dependencies(
                            &compiler,
                            None,
                            &fixture.tools,
                            &fixture.immutable_roots,
                            &fixture.cancellation,
                        );

                        prop_assert!(prepared.is_some());
                        prop_assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                        prop_assert!(!fixture.cancellation.requested());
                        prop_assert_eq!(
                            fs::read_dir(&fixture.cache_root)
                                .expect("cache root")
                                .map(|entry| entry.expect("cache entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::new()
                        );
                        for (path, expected_file, expected_bytes) in &fixture.frame.files {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                        }
                        for (path, expected_directory, expected_names) in &fixture.frame.directories {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("frame entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        Ok(())
                    })?;
                }
                #[test]
                fn preserves_withholds_instrumented_preparation_without_tasks(_fixed in Just(())) {
                    with_preparation_fixture(|fixture, workspace| {
                        fixture.frame.directories.push(fixture.owned_frame.clone());
                        let compiler = fixture.compiler(Case::Succeeded, workspace);
                        let empty_execution = fixture.empty_execution();
                    let expected_requests = Vec::new();

                        let prepared = empty_execution.prepare_dependencies(
                            &compiler,
                            Some(&fixture.cache),
                            &fixture.tools,
                            &fixture.immutable_roots,
                            &fixture.cancellation,
                        );

                        prop_assert!(prepared.is_none());
                        prop_assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                        prop_assert!(!fixture.cancellation.requested());
                        prop_assert_eq!(
                            fs::read_dir(&fixture.cache_root)
                                .expect("cache root")
                                .map(|entry| entry.expect("cache entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::new()
                        );
                        prop_assert_eq!(
                            fs::symlink_metadata(&fixture.target)
                                .expect_err("preparation target remains absent")
                                .kind(),
                            ErrorKind::NotFound
                        );
                        for (path, expected_file, expected_bytes) in &fixture.frame.files {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                        }
                        for (path, expected_directory, expected_names) in &fixture.frame.directories {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("frame entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        Ok(())
                    })?;
                }
                #[test]
                fn preserves_withholds_instrumented_preparation_before_a_cancelled_child(_fixed in Just(())) {
                    with_preparation_fixture(|fixture, workspace| {
                        fixture.cancellation.request();
                        fixture.frame.directories.push(fixture.owned_frame.clone());
                        let compiler = fixture.compiler(Case::Succeeded, workspace);
                        let expected_requests = Vec::new();

                        let prepared = fixture.execution.prepare_dependencies(
                            &compiler,
                            Some(&fixture.cache),
                            &fixture.tools,
                            &fixture.immutable_roots,
                            &fixture.cancellation,
                        );

                        prop_assert!(prepared.is_none());
                        prop_assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                        prop_assert!(fixture.cancellation.requested());
                        prop_assert_eq!(
                            fs::read_dir(&fixture.cache_root)
                                .expect("cache root")
                                .map(|entry| entry.expect("cache entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::new()
                        );
                        prop_assert_eq!(
                            fs::symlink_metadata(&fixture.target)
                                .expect_err("preparation target remains absent")
                                .kind(),
                            ErrorKind::NotFound
                        );
                        for (path, expected_file, expected_bytes) in &fixture.frame.files {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                        }
                        for (path, expected_directory, expected_names) in &fixture.frame.directories {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("frame entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        Ok(())
                    })?;
                }
                #[test]
                fn preserves_withholds_instrumented_publication_after_a_failed_child(_fixed in Just(())) {
                    with_preparation_fixture(|fixture, workspace| {
                        fixture.arrange_private_dependency_frame();
                        fixture.frame.files.push((
                            fixture.cache_root.join("publication.lock"),
                            true,
                            Vec::new(),
                        ));
                        fixture.frame.directories.push(fixture.owned_frame.clone());
                        let compiler = fixture.compiler(Case::DriverFailed, workspace);
                        let expected_requests = vec![(fixture.expected_request.clone(), false)];

                        let prepared = fixture.execution.prepare_dependencies(
                            &compiler,
                            Some(&fixture.cache),
                            &fixture.tools,
                            &fixture.immutable_roots,
                            &fixture.cancellation,
                        );

                        prop_assert!(prepared.is_none());
                        prop_assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                        prop_assert!(!fixture.cancellation.requested());
                        prop_assert_eq!(
                            fs::read_dir(&fixture.cache_root)
                                .expect("cache root")
                                .map(|entry| entry.expect("cache entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::from([OsString::from("publication.lock")])
                        );
                        for (path, expected_file, expected_bytes) in &fixture.frame.files {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                        }
                        for (path, expected_directory, expected_names) in &fixture.frame.directories {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("frame entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        Ok(())
                    })?;
                }
                #[test]
                fn preserves_withholds_instrumented_publication_after_spawn_refusal(_fixed in Just(())) {
                    with_preparation_fixture(|fixture, workspace| {
                        fixture.frame.files.push((
                            fixture.cache_root.join("publication.lock"),
                            true,
                            Vec::new(),
                        ));
                        fixture.frame.directories.push(fixture.owned_frame.clone());
                        let compiler = fixture.compiler(Case::SpawnFailed, workspace);
                        let expected_requests = Vec::new();

                        let prepared = fixture.execution.prepare_dependencies(
                            &compiler,
                            Some(&fixture.cache),
                            &fixture.tools,
                            &fixture.immutable_roots,
                            &fixture.cancellation,
                        );

                        prop_assert!(prepared.is_none());
                        prop_assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                        prop_assert!(!fixture.cancellation.requested());
                        prop_assert_eq!(
                            fs::read_dir(&fixture.cache_root)
                                .expect("cache root")
                                .map(|entry| entry.expect("cache entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::from([OsString::from("publication.lock")])
                        );
                        prop_assert_eq!(
                            fs::symlink_metadata(&fixture.target)
                                .expect_err("preparation target remains absent")
                                .kind(),
                            ErrorKind::NotFound
                        );
                        for (path, expected_file, expected_bytes) in &fixture.frame.files {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                        }
                        for (path, expected_directory, expected_names) in &fixture.frame.directories {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("frame entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        Ok(())
                    })?;
                }
                #[test]
                fn preserves_withholds_instrumented_preparation_when_cancelled_during_admission(_fixed in Just(())) {
                    with_preparation_fixture(|fixture, workspace| {
                        fixture.frame.files.push((
                            fixture.cache_root.join("publication.lock"),
                            true,
                            Vec::new(),
                        ));
                        fixture.frame.directories.push(fixture.owned_frame.clone());
                        let compiler = fixture.compiler(Case::CancelDuring, workspace);
                        let expected_requests = Vec::new();

                        let prepared = fixture.execution.prepare_dependencies(
                            &compiler,
                            Some(&fixture.cache),
                            &fixture.tools,
                            &fixture.immutable_roots,
                            &fixture.cancellation,
                        );

                        prop_assert!(prepared.is_none());
                        prop_assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                        prop_assert!(fixture.cancellation.requested());
                        prop_assert_eq!(
                            fs::read_dir(&fixture.cache_root)
                                .expect("cache root")
                                .map(|entry| entry.expect("cache entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::from([OsString::from("publication.lock")])
                        );
                        prop_assert_eq!(
                            fs::symlink_metadata(&fixture.target)
                                .expect_err("preparation target remains absent")
                                .kind(),
                            ErrorKind::NotFound
                        );
                        for (path, expected_file, expected_bytes) in &fixture.frame.files {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                        }
                        for (path, expected_directory, expected_names) in &fixture.frame.directories {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("frame entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        Ok(())
                    })?;
                }
                #[test]
                fn preserves_withholds_instrumented_publication_when_cancelled_after_the_child(_fixed in Just(())) {
                    with_preparation_fixture(|fixture, workspace| {
                        fixture.arrange_private_dependency_frame();
                        fixture.frame.files.push((
                            fixture.cache_root.join("publication.lock"),
                            true,
                            Vec::new(),
                        ));
                        fixture.frame.directories.push(fixture.owned_frame.clone());
                        let compiler = fixture.compiler(Case::CancelAfter, workspace);
                        let expected_requests = vec![(fixture.expected_request.clone(), false)];

                        let prepared = fixture.execution.prepare_dependencies(
                            &compiler,
                            Some(&fixture.cache),
                            &fixture.tools,
                            &fixture.immutable_roots,
                            &fixture.cancellation,
                        );

                        prop_assert!(prepared.is_none());
                        prop_assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                        prop_assert!(fixture.cancellation.requested());
                        prop_assert_eq!(
                            fs::read_dir(&fixture.cache_root)
                                .expect("cache root")
                                .map(|entry| entry.expect("cache entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::from([OsString::from("publication.lock")])
                        );
                        for (path, expected_file, expected_bytes) in &fixture.frame.files {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                        }
                        for (path, expected_directory, expected_names) in &fixture.frame.directories {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("frame entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        Ok(())
                    })?;
                }
                #[test]
                fn preserves_retains_an_existing_instrumented_preparation_target(_fixed in Just(())) {
                    with_preparation_fixture(|fixture, workspace| {
                        fs::create_dir_all(&fixture.target).expect("preexisting target");
                        fixture
                            .frame
                            .directories
                            .push((fixture.target.clone(), true, BTreeSet::new()));
                        fixture
                            .owned_frame
                            .2
                            .insert(OsString::from("coverage-build-seed"));
                        fixture.frame.directories.push(fixture.owned_frame.clone());
                        let compiler = fixture.compiler(Case::Succeeded, workspace);
                        let expected_requests = Vec::new();

                        let prepared = fixture.execution.prepare_dependencies(
                            &compiler,
                            Some(&fixture.cache),
                            &fixture.tools,
                            &fixture.immutable_roots,
                            &fixture.cancellation,
                        );

                        prop_assert!(prepared.is_none());
                        prop_assert_eq!(&*compiler.requests.borrow(), &expected_requests);
                        prop_assert!(!fixture.cancellation.requested());
                        prop_assert_eq!(
                            fs::read_dir(&fixture.cache_root)
                                .expect("cache root")
                                .map(|entry| entry.expect("cache entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::new()
                        );
                        for (path, expected_file, expected_bytes) in &fixture.frame.files {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_file(),
                                *expected_file
                            );
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), expected_bytes);
                        }
                        for (path, expected_directory, expected_names) in &fixture.frame.directories {
                            prop_assert_eq!(
                                fs::symlink_metadata(path).expect("kind").is_dir(),
                                *expected_directory
                            );
                            let names = fs::read_dir(path)
                                .expect("directory")
                                .map(|entry| entry.expect("frame entry").file_name())
                                .collect::<BTreeSet<_>>();
                            prop_assert_eq!(&names, expected_names);
                        }
                        Ok(())
                    })?;
                }
            }
        }

        /// The `from_snapshot` contract over every captured-input scenario.
        mod from_snapshot {
            use super::super::super::tests::plan_with_jobs;
            use super::super::super::{CoverageExecution, Error};
            use crate::coverage::TargetSpan;
            use crate::failure::FailureClass;
            use crate::git::blob::TreeSources;
            use crate::git::command::{Completion as GitCompletion, Error as GitError, Runner};
            use crate::model::repository::{
                AbsolutePath, BuildConfiguration, FeatureSelection, MAX_PATH_BYTES, ObjectId,
                Profile, RepositoryPath, TargetTriple,
            };
            use crate::plan::task_root_name;
            use core::error::Error as _;
            use core::num::{NonZeroI32, NonZeroUsize};
            use proptest::prelude::{any, prop_assert, prop_assert_eq, proptest};
            use proptest::string::string_regex;
            use proptest::test_runner::Config;
            use std::path::{Path, PathBuf};

            fn after_tree() -> ObjectId {
                ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                    .expect("the after tree must parse")
            }

            fn absolute(path: impl AsRef<Path>) -> AbsolutePath {
                AbsolutePath::parse(&path.as_ref().to_string_lossy())
                    .expect("the generated absolute path must parse")
            }

            fn long_root() -> AbsolutePath {
                let relative = "a/".repeat(2045);
                absolute(format!("/{}", relative.trim_end_matches('/')))
            }

            #[derive(Debug)]
            struct Captured {
                source: Option<String>,
            }

            #[expect(
                clippy::missing_trait_methods,
                reason = "the generated source fixture retains the cancellable defaults"
            )]
            impl Runner for Captured {
                fn run(&self, arguments: &[&str]) -> Result<GitCompletion, GitError> {
                    if arguments.first() == Some(&"ls-tree") {
                        return Ok(GitCompletion::Succeeded {
                            stdout: self.source.as_ref().map_or_else(String::new, |_source| {
                                let path = arguments
                                    .last()
                                    .and_then(|argument| argument.strip_prefix(":(top,literal)"))
                                    .expect("the listing must carry a root-relative literal path");
                                format!("100644 blob {}\t{path}\0", after_tree())
                            }),
                        });
                    }
                    self.source.as_ref().map_or_else(
                        || {
                            Ok(GitCompletion::Refused {
                                code: NonZeroI32::MIN,
                                stderr: "the generated source disappeared".to_owned(),
                            })
                        },
                        |source| {
                            Ok(GitCompletion::Succeeded {
                                stdout: source.clone(),
                            })
                        },
                    )
                }

                fn run_with_index(
                    &self,
                    _index_file: &Path,
                    arguments: &[&str],
                ) -> Result<GitCompletion, GitError> {
                    self.run(arguments)
                }
            }

            #[derive(Debug)]
            struct RefusingSource;

            #[expect(
                clippy::missing_trait_methods,
                reason = "the generated refusal fixture retains the cancellable defaults"
            )]
            impl Runner for RefusingSource {
                fn run(&self, arguments: &[&str]) -> Result<GitCompletion, GitError> {
                    Err(GitError::Spawn {
                        arguments: arguments
                            .iter()
                            .map(|argument| (*argument).to_owned())
                            .collect(),
                        detail: "generated Git source lookup unavailable".to_owned(),
                    })
                }

                fn run_with_index(
                    &self,
                    _index_file: &Path,
                    arguments: &[&str],
                ) -> Result<GitCompletion, GitError> {
                    self.run(arguments)
                }
            }

            fn snapshot(runner: &dyn Runner) -> TreeSources<'_> {
                TreeSources::new(runner, after_tree(), after_tree())
            }

            proptest! {
                #![proptest_config(Config::with_cases(16))]

                #[test]
                fn classifies_every_generated_captured_input_partition(
                    source in string_regex("[a-z]{32,64}")
                        .expect("the source pattern must compile"),
                    short_source in string_regex("[a-z]{0,31}")
                        .expect("the short-source pattern must compile"),
                    workspace_name in string_regex("[a-z]{1,8}")
                        .expect("the workspace pattern must compile"),
                    owned_name in string_regex("[0-9]{1,8}")
                        .expect("the owned-root pattern must compile"),
                    high_concurrency in any::<bool>(),
                ) {
                    let jobs = if high_concurrency {
                        NonZeroUsize::new(2).expect("two must be nonzero")
                    } else {
                        NonZeroUsize::MIN
                    };
                    let configuration = BuildConfiguration {
                        target: TargetTriple::parse("x86_64-unknown-linux-gnu")
                            .expect("the target must parse"),
                        profile: Profile::Test,
                        features: FeatureSelection::Default,
                    };
                    let valid_workspace = absolute(format!("/workspace/{workspace_name}"));
                    let valid_owned = absolute(format!("/owned/{owned_name}"));
                    let valid_git = Captured {
                        source: Some(source.clone()),
                    };
                    let valid_captured = snapshot(&valid_git);

                    let execution = CoverageExecution::from_snapshot(
                        plan_with_jobs(jobs),
                        &valid_captured,
                        &valid_workspace,
                        &valid_owned,
                        &configuration,
                    )
                    .expect("every generated valid snapshot must build");
                    let expected_plan = plan_with_jobs(jobs);
                    prop_assert_eq!(execution.after_tree(), valid_captured.after_tree());
                    prop_assert_eq!(execution.plan(), &expected_plan);
                    for task in execution.plan().plan().tasks() {
                        let (context, target) = execution
                            .input(task.id())
                            .expect("every generated task must retain one input");
                        let expected_target = TargetSpan::of(
                            absolute(format!("{valid_workspace}/src/lib.rs")),
                            &source,
                            task.target().id().span,
                        )
                        .expect("the generated target span must build");
                        let expected_root =
                            PathBuf::from(format!("{valid_owned}/{}", task_root_name(task.id())));
                        prop_assert_eq!(target, &expected_target);
                        prop_assert_eq!(
                            &context.workspace,
                            &PathBuf::from(valid_workspace.to_string())
                        );
                        prop_assert_eq!(&context.task_root, &expected_root);
                        prop_assert_eq!(
                            &context.lockfile,
                            &PathBuf::from(valid_owned.to_string()).join("Cargo.lock")
                        );
                        prop_assert_eq!(&context.configuration, &configuration);
                    }

                    let absent = Captured { source: None };
                    let absent_captured = snapshot(&absent);
                    let absent_error = CoverageExecution::from_snapshot(
                        plan_with_jobs(jobs),
                        &absent_captured,
                        &valid_workspace,
                        &valid_owned,
                        &configuration,
                    )
                    .expect_err("an absent generated source must refuse");
                    prop_assert_eq!(
                        absent_error,
                        Error::CapturedSource {
                            path: RepositoryPath::parse("src/lib.rs")
                                .expect("the target path must parse"),
                        }
                    );

                    let refusing = RefusingSource;
                    let refusing_captured = snapshot(&refusing);
                    let refusal_error = CoverageExecution::from_snapshot(
                        plan_with_jobs(jobs),
                        &refusing_captured,
                        &valid_workspace,
                        &valid_owned,
                        &configuration,
                    )
                    .expect_err("a generated operational refusal must survive");
                    prop_assert_eq!(refusal_error.class(), FailureClass::Tooling);
                    prop_assert!(
                        refusal_error
                            .to_string()
                            .contains("generated Git source lookup unavailable")
                    );
                    prop_assert!(refusal_error.source().is_some());
                    prop_assert!(
                        matches!(refusal_error, Error::CapturedSourceRead { .. }),
                        "an operational refusal must retain captured-source identity"
                    );

                    let overflow_workspace = long_root();
                    let overflow_git = Captured {
                        source: Some(source),
                    };
                    let workspace_captured = snapshot(&overflow_git);
                    let workspace_path = format!("{overflow_workspace}/src/lib.rs");
                    let expected_workspace_error = Error::InputPath {
                        detail: format!(
                            "path is {} bytes, above the {MAX_PATH_BYTES}-byte limit",
                            workspace_path.len().wrapping_sub(1)
                        ),
                        path: workspace_path,
                    };
                    let workspace_result = CoverageExecution::from_snapshot(
                        plan_with_jobs(jobs),
                        &workspace_captured,
                        &overflow_workspace,
                        &valid_owned,
                        &configuration,
                    );
                    prop_assert_eq!(workspace_result, Err(expected_workspace_error));

                    let owned_workspace = absolute(format!("/workspace/{workspace_name}"));
                    let overflow_owned = long_root();
                    let owned_captured = snapshot(&overflow_git);
                    let first_task_id = plan_with_jobs(jobs)
                        .plan()
                        .tasks()
                        .first()
                        .expect("the generated plan must contain a task")
                        .id()
                        .clone();
                    let owned_path =
                        format!("{overflow_owned}/{}", task_root_name(&first_task_id));
                    let expected_owned_error = Error::InputPath {
                        detail: format!(
                            "path is {} bytes, above the {MAX_PATH_BYTES}-byte limit",
                            owned_path.len().wrapping_sub(1)
                        ),
                        path: owned_path,
                    };
                    let owned_result = CoverageExecution::from_snapshot(
                        plan_with_jobs(jobs),
                        &owned_captured,
                        &owned_workspace,
                        &overflow_owned,
                        &configuration,
                    );
                    prop_assert_eq!(owned_result, Err(expected_owned_error));

                    let topology_captured = snapshot(&overflow_git);
                    let expected_topology_error = Error::InvalidTopology {
                        detail: "the task root lies inside the repository",
                    };
                    let topology_result = CoverageExecution::from_snapshot(
                        plan_with_jobs(jobs),
                        &topology_captured,
                        &owned_workspace,
                        &owned_workspace,
                        &configuration,
                    );
                    prop_assert_eq!(topology_result, Err(expected_topology_error));

                    let short_git = Captured {
                        source: Some(short_source),
                    };
                    let short_captured = snapshot(&short_git);
                    let span_error = CoverageExecution::from_snapshot(
                        plan_with_jobs(jobs),
                        &short_captured,
                        &owned_workspace,
                        &absolute(format!("/owned/{owned_name}")),
                        &configuration,
                    )
                    .expect_err("a generated stale target span must refuse");
                    prop_assert!(
                        matches!(span_error, Error::TargetSpan { .. }),
                        "a short generated source must retain target-span identity"
                    );
                }
            }
        }

        /// The `after_tree` contract over generated object IDs.
        mod after_tree {
            use super::super::super::tests::coverage_execution;
            use crate::model::repository::ObjectId;
            use proptest::prelude::{prop_assert_eq, proptest};
            use proptest::string::string_regex;

            proptest! {
                #[test]
                fn preserves_every_generated_object_id(
                    object_id in string_regex("[0-9a-f]{40}")
                        .expect("the object-ID pattern must compile"),
                ) {
                    let expected = ObjectId::parse(&object_id)
                        .expect("the generated object ID must parse");
                    let execution = coverage_execution(expected);

                    let after_tree = execution.after_tree();

                    prop_assert_eq!(after_tree, expected);
                }
            }
        }

        /// The `plan` contract over generated concurrency limits.
        mod plan {
            use super::super::super::tests::{coverage_execution_with_plan, plan_with_jobs};
            use crate::model::repository::ObjectId;
            use core::num::NonZeroUsize;
            use proptest::prelude::{any, prop_assert_eq, proptest};

            proptest! {
                #[test]
                fn preserves_each_generated_concurrency_limit(high_concurrency in any::<bool>()) {
                    let after_tree = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                        .expect("the object ID must parse");
                    let concurrency = if high_concurrency {
                        NonZeroUsize::new(2).expect("two must be nonzero")
                    } else {
                        NonZeroUsize::MIN
                    };
                    let execution = coverage_execution_with_plan(
                        after_tree,
                        plan_with_jobs(concurrency),
                    );
                    let expected = plan_with_jobs(concurrency);

                    let plan = execution.plan();

                    prop_assert_eq!(plan, &expected);
                }
            }
        }

        /// The execution `input` contract over present and absent task IDs.
        mod input {
            use super::super::super::tests::coverage_execution::input::scenario_matrix;
            use proptest::prelude::{any, prop_assert_eq, proptest};
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(4))]

                #[test]
                fn preserves_each_lookup_in_generated_order(reverse in any::<bool>()) {
                    prop_assert_eq!(scenario_matrix(reverse), 2);
                }
            }
        }
    }

    pub(super) mod context {
        /// The `new` contract over every topology relationship.
        mod new {
            use super::super::super::{Context, Error};
            use crate::model::repository::{
                AbsolutePath, BuildConfiguration, FeatureSelection, Profile, TargetTriple,
            };
            use proptest::prelude::{prop_assert_eq, proptest};
            use proptest::string::string_regex;
            use std::path::{Path, PathBuf};

            fn absolute(path: &Path) -> AbsolutePath {
                AbsolutePath::parse(&path.to_string_lossy())
                    .expect("the generated absolute path must parse")
            }

            proptest! {
                #[test]
                fn classifies_every_generated_topology(
                    workspace_name in string_regex("[a-z]{1,8}")
                        .expect("the workspace pattern must compile"),
                    task_name in string_regex("[0-9]{1,8}")
                        .expect("the task pattern must compile"),
                ) {
                    let workspace = PathBuf::from(format!("/workspace/{workspace_name}"));
                    let internal_task = workspace.join("task");
                    let containing_task = PathBuf::from(format!("/owned/{task_name}"));
                    let contained_workspace = containing_task.join("repository");
                    let disjoint_task = containing_task.join("task");
                    let lockfile = Path::new("/owned/Cargo.lock");
                    let configuration = BuildConfiguration {
                        target: TargetTriple::parse("x86_64-unknown-linux-gnu")
                            .expect("the target must parse"),
                        profile: Profile::Test,
                        features: FeatureSelection::Default,
                    };

                    let actual = [
                        Context::new(
                            &absolute(&workspace),
                            &absolute(&workspace),
                            lockfile,
                            &configuration,
                        ),
                        Context::new(
                            &absolute(&workspace),
                            &absolute(&internal_task),
                            lockfile,
                            &configuration,
                        ),
                        Context::new(
                            &absolute(&contained_workspace),
                            &absolute(&containing_task),
                            lockfile,
                            &configuration,
                        ),
                        Context::new(
                            &absolute(&workspace),
                            &absolute(&disjoint_task),
                            lockfile,
                            &configuration,
                        ),
                    ];
                    let expected = [
                        Err(Error::InvalidTopology {
                            detail: "the workspace and task root are equal",
                        }),
                        Err(Error::InvalidTopology {
                            detail: "the task root lies inside the repository",
                        }),
                        Err(Error::InvalidTopology {
                            detail: "the task root contains the repository",
                        }),
                        Ok(Context {
                            workspace,
                            task_root: disjoint_task,
                            lockfile: lockfile.to_path_buf(),
                            configuration,
                        }),
                    ];

                    prop_assert_eq!(actual, expected);
                }
            }
        }

        /// The `environment` contract over generated task roots.
        mod environment {
            use super::super::super::tests::context;
            use super::super::super::{BRANCH_TOOLCHAIN, TOOLCHAIN_VARIABLE};
            use proptest::prelude::{prop_assert_eq, proptest};
            use proptest::string::string_regex;

            proptest! {
                #[test]
                fn preserves_every_generated_task_root(
                    task in string_regex("[a-z][a-z0-9]{0,15}")
                        .expect("the task-root pattern must compile"),
                ) {
                    let task_root = format!("/owned/{task}");
                    let context = context(&task_root);

                    let environment = context.environment();
                    let expected = vec![
                        (
                            "CARGO_TARGET_DIR".to_owned(),
                            format!("{task_root}/target"),
                        ),
                        (
                            "CARGO_BUILD_BUILD_DIR".to_owned(),
                            format!("{task_root}/target"),
                        ),
                        (
                            "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
                            "/owned/Cargo.lock".to_owned(),
                        ),
                        (TOOLCHAIN_VARIABLE.to_owned(), BRANCH_TOOLCHAIN.to_owned()),
                    ];

                    prop_assert_eq!(environment, expected);
                }
            }
        }

        /// The `is_disjoint_from` contract over generated root relationships.
        mod is_disjoint_from {
            use super::super::super::tests::context;
            use proptest::prelude::{prop_assert, proptest};
            use proptest::string::string_regex;

            proptest! {
                #[test]
                fn accepts_every_pair_of_distinct_sibling_roots(
                    first_name in string_regex("[a-z]{1,8}")
                        .expect("the first root pattern must compile"),
                    second_name in string_regex("[0-9]{1,8}")
                        .expect("the second root pattern must compile"),
                ) {
                    let first = context(format!("/owned/{first_name}"));
                    let second = context(format!("/owned/{second_name}"));

                    let disjoint = first.is_disjoint_from(&second);

                    prop_assert!(disjoint);
                }

                #[test]
                fn rejects_every_identical_root(
                    root in string_regex("[a-z][a-z0-9]{0,15}")
                        .expect("the root pattern must compile"),
                ) {
                    let first = context(format!("/owned/{root}"));
                    let second = context(format!("/owned/{root}"));

                    let disjoint = first.is_disjoint_from(&second);

                    prop_assert!(!disjoint);
                }

                #[test]
                fn rejects_every_left_parent_root(
                    parent in string_regex("[a-z][a-z0-9]{0,7}")
                        .expect("the parent pattern must compile"),
                    child in string_regex("[a-z][a-z0-9]{0,7}")
                        .expect("the child pattern must compile"),
                ) {
                    let left = context(format!("/owned/{parent}"));
                    let right = context(format!("/owned/{parent}/{child}"));

                    let disjoint = left.is_disjoint_from(&right);

                    prop_assert!(!disjoint);
                }

                #[test]
                fn rejects_every_right_parent_root(
                    parent in string_regex("[a-z][a-z0-9]{0,7}")
                        .expect("the parent pattern must compile"),
                    child in string_regex("[a-z][a-z0-9]{0,7}")
                        .expect("the child pattern must compile"),
                ) {
                    let left = context(format!("/owned/{parent}/{child}"));
                    let right = context(format!("/owned/{parent}"));

                    let disjoint = left.is_disjoint_from(&right);

                    prop_assert!(!disjoint);
                }
            }
        }

        /// The `report_directory` contract over generated task roots.
        mod report_directory {
            use super::super::super::tests::context;
            use proptest::prelude::{prop_assert_eq, proptest};
            use proptest::string::string_regex;
            use std::path::PathBuf;

            proptest! {
                #[test]
                fn preserves_every_generated_task_root(
                    task in string_regex("[a-z][a-z0-9]{0,15}")
                        .expect("the task-root pattern must compile"),
                ) {
                    let task_root = format!("/owned/{task}");
                    let context = context(&task_root);

                    let directory = context.report_directory();
                    let expected = PathBuf::from(format!("{task_root}/report"));

                    prop_assert_eq!(directory, expected);
                }
            }
        }

        /// The `report_path` contract over generated task roots.
        mod report_path {
            use super::super::super::tests::context;
            use proptest::prelude::{prop_assert_eq, proptest};
            use proptest::string::string_regex;
            use std::path::PathBuf;

            proptest! {
                #[test]
                fn preserves_every_generated_task_root(
                    task in string_regex("[a-z][a-z0-9]{0,15}")
                        .expect("the task-root pattern must compile"),
                ) {
                    let task_root = format!("/owned/{task}");
                    let context = context(&task_root);

                    let path = context.report_path();
                    let expected = PathBuf::from(format!("{task_root}/report/coverage.json"));

                    prop_assert_eq!(path, expected);
                }
            }
        }

        /// The `target_directory` contract over generated task roots.
        mod target_directory {
            use super::super::super::tests::context;
            use proptest::prelude::{prop_assert_eq, proptest};
            use proptest::string::string_regex;
            use std::path::PathBuf;

            proptest! {
                #[test]
                fn preserves_every_generated_task_root(
                    task in string_regex("[a-z][a-z0-9]{0,15}")
                        .expect("the task-root pattern must compile"),
                ) {
                    let task_root = format!("/owned/{task}");
                    let context = context(&task_root);

                    let directory = context.target_directory();
                    let expected = PathBuf::from(format!("{task_root}/target"));

                    prop_assert_eq!(directory, expected);
                }
            }
        }
    }

    pub(super) mod error {
        #[expect(
            clippy::module_inception,
            reason = "the contract path mirrors the exact Rust source identity"
        )]
        pub(in super::super) mod error {
            #[expect(
                clippy::module_inception,
                reason = "the contract path mirrors the exact Rust source identity"
            )]
            pub(in super::super::super) mod error {
                /// The error `source` contract over every source-presence branch.
                mod source {
                    use super::super::super::super::super::tests::error::error::error::source::scenario_matrix;
                    use proptest::prelude::{any, prop_assert_eq, proptest};
                    use proptest::test_runner::Config;

                    proptest! {
                        #![proptest_config(Config::with_cases(4))]

                        #[test]
                        fn preserves_every_scenario_in_each_generated_order(reverse in any::<bool>()) {
                            prop_assert_eq!(scenario_matrix(reverse), 12);
                        }
                    }
                }
            }
        }

        pub(in super::super) mod fmt {
            pub(in super::super::super) mod display {
                /// The error `fmt` contract over every formatting branch.
                mod fmt {
                    use super::super::super::super::super::tests::error::fmt::display::fmt::scenario_matrix;
                    use proptest::prelude::{any, prop_assert_eq, proptest};
                    use proptest::test_runner::Config;

                    proptest! {
                        #![proptest_config(Config::with_cases(4))]

                        #[test]
                        fn preserves_every_scenario_in_each_generated_order(reverse in any::<bool>()) {
                            prop_assert_eq!(scenario_matrix(reverse), 12);
                        }
                    }
                }
            }
        }

        /// The error `class` contract over every refusal variant.
        mod class {
            use super::super::super::tests::error::class::scenario_matrix;
            use proptest::prelude::{any, prop_assert_eq, proptest};
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(4))]

                #[test]
                fn preserves_every_scenario_in_generated_order(reverse in any::<bool>()) {
                    prop_assert_eq!(scenario_matrix(reverse), 12);
                }
            }
        }

        /// The `into_child_result` contract over every transfer branch.
        mod into_child_result {
            use super::super::super::tests::error::into_child_result::scenario_matrix;
            use proptest::prelude::{any, prop_assert_eq, proptest};
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(4))]

                #[test]
                fn preserves_every_scenario_in_generated_order(reverse in any::<bool>()) {
                    prop_assert_eq!(scenario_matrix(reverse), 4);
                }
            }
        }

        pub(in super::super) mod from {
            mod process {
                mod error {
                    /// The `From<process::Error>::from` property contract.
                    use super::super::super::super::super::Error;
                    use crate::process::Error as ProcessError;
                    use proptest::prelude::{prop_assert_eq, proptest};
                    use proptest::string::string_regex;

                    proptest! {
                        #[test]
                        fn retains_every_generated_typed_source(
                            command in string_regex("[a-z][a-z0-9 -]{0,31}")
                                .expect("the command pattern must compile"),
                            detail in string_regex("[a-z][a-z0-9 -]{0,31}")
                                .expect("the detail pattern must compile"),
                        ) {
                            let source = ProcessError::Spawn { command, detail };

                            let error = Error::from(source.clone());
                            let expected = Error::Child { source };

                            prop_assert_eq!(error, expected);
                        }
                    }
                }
            }

            mod selection {
                mod error {
                    /// The `From<selection::Error>::from` property contract.
                    use super::super::super::super::super::Error;
                    use crate::contracts::selection;
                    use proptest::prelude::{prop_assert_eq, proptest};
                    use proptest::string::string_regex;

                    proptest! {
                        #[test]
                        fn retains_every_generated_typed_source(
                            missing in string_regex("[a-z][a-z0-9_:]{0,31}")
                                .expect("the missing-test pattern must compile"),
                            extra in string_regex("[a-z][a-z0-9_:]{0,31}")
                                .expect("the extra-test pattern must compile"),
                        ) {
                            let source = selection::Error::Projection {
                                missing: vec![missing],
                                extra: vec![extra],
                            };

                            let error = Error::from(source.clone());
                            let expected = Error::Selection { source };

                            prop_assert_eq!(error, expected);
                        }
                    }
                }
            }
        }
    }

    pub(super) mod coverage_runner {
        /// The runner-construction contract over generated executor and concurrency inputs.
        mod new {
            use super::super::super::tests::coverage_runner::new::preserves_inputs_and_empty_reports;
            use core::num::NonZeroUsize;
            use proptest::prelude::{any, proptest};

            proptest! {
                #[test]
                fn preserves_every_generated_input_with_no_reports(
                    executor in any::<u8>(),
                    high_concurrency in any::<bool>(),
                ) {
                    let concurrency = if high_concurrency {
                        NonZeroUsize::new(2).expect("two jobs must be valid")
                    } else {
                        NonZeroUsize::MIN
                    };

                    preserves_inputs_and_empty_reports(executor, concurrency);
                }
            }
        }

        /// The caller-cancellation contract over each scheduler topology.
        mod run_all_with_cancellation {
            use super::super::super::tests::coverage_runner::run_all_with_cancellation::pre_requested_cancellation;
            use crate::model::task::{TerminalState, Withheld};
            use core::num::NonZeroUsize;
            use proptest::prelude::{Just, prop_assert_eq, prop_oneof, proptest};

            proptest! {
                #[test]
                fn preserves_pre_requested_cancellation_for_every_scheduler_topology(
                    concurrency in prop_oneof![
                        Just(NonZeroUsize::MIN),
                        Just(NonZeroUsize::new(2).expect("two jobs must be valid")),
                    ],
                ) {
                    let (runner, cancellation) = pre_requested_cancellation(concurrency);

                    let outcomes = runner.run_all_with_cancellation(&cancellation);

                    prop_assert_eq!(
                        outcomes
                            .iter()
                            .map(|outcome| &outcome.state)
                            .collect::<Vec<_>>(),
                        [
                            &TerminalState::Withheld {
                                reason: Withheld::Unstarted,
                            },
                            &TerminalState::Withheld {
                                reason: Withheld::Unstarted,
                            },
                        ]
                    );
                    prop_assert_eq!(
                        runner.reports().expect("the reports must remain readable"),
                        []
                    );
                    let requests = runner
                        .executor
                        .requests()
                        .lock()
                        .expect("the request lock must remain readable")
                        .clone();
                    prop_assert_eq!(
                        requests.as_slice(),
                        []
                    );
                }
            }
        }

        /// The runner `reports` contract over successful and poisoned reads.
        mod reports {
            use super::super::super::tests::coverage_runner::reports::scenario_matrix;
            use proptest::prelude::{any, prop_assert_eq, proptest};
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(4))]

                #[test]
                fn preserves_every_scenario_in_generated_order(reverse in any::<bool>()) {
                    prop_assert_eq!(scenario_matrix(reverse), 2);
                }
            }
        }

        pub(in super::super) mod task_runner {
            /// The task-runner `run` contract over every terminal scenario.
            mod run {
                use super::super::super::super::tests::coverage_execution::task_runner_scenario_matrix;
                use proptest::prelude::{any, prop_assert_eq, proptest};
                use proptest::strategy::Just;
                use proptest::test_runner::Config;

                use crate::adapters::coverage::tests::coverage_execution::{
                    COVERED, dependency_copy_fixture, fallback_fixture,
                };
                use crate::failure::FailureClass;
                use crate::model::task::{TerminalState, Withheld};
                use crate::process::Cancellation;
                use crate::scheduler::{RunnerFailure, TaskRunner};
                use proptest::prelude::prop_assert;
                use rustix::io::Errno;
                use std::collections::BTreeSet;
                use std::ffi::OsString;
                use std::fs;
                use std::io::{self, ErrorKind};
                // These fixed lifecycle scenarios use singleton inputs and retain cap4.
                proptest! {
                    #![proptest_config(Config::with_cases(4))]
                    #[test]
                    fn preserves_copies_dependencies_without_profiles(_fixed in Just(())) {
                        let fixture = dependency_copy_fixture();
                        let expected_requests = vec![fixture.expected_request.clone()];

                        let result = TaskRunner::run(&fixture.runner, &fixture.task, &Cancellation::new());

                        prop_assert_eq!(result.expect("coverage"), fixture.expected_state);
                        prop_assert_eq!(
                            fixture.runner.reports().expect("reports"),
                            fixture.expected_reports
                        );
                        prop_assert_eq!(
                            &*fixture.runner.executor.requests.lock().expect("requests"),
                            &expected_requests
                        );
                        prop_assert_eq!(
                            fs::symlink_metadata(
                                fixture
                                    .target
                                    .join("debug/deps/dependency-000000000000abcd.profraw")
                            )
                            .expect_err("profiles stay excluded")
                            .kind(),
                            ErrorKind::NotFound
                        );
                        for (path, bytes) in &fixture.files {
                            prop_assert!(fs::symlink_metadata(path).expect("file kind").is_file());
                            prop_assert_eq!(&fs::read(path).expect("file bytes"), bytes);
                        }
                        for (path, names) in &fixture.directories {
                            prop_assert!(fs::symlink_metadata(path).expect("directory kind").is_dir());
                            prop_assert_eq!(
                                &fs::read_dir(path)
                                    .expect("directory")
                                    .map(|entry| entry.expect("entry").file_name())
                                    .collect::<BTreeSet<_>>(),
                                names
                            );
                        }
                    }
                    #[test]
                    fn preserves_withholds_before_dependency_copy(_fixed in Just(())) {
                        let fixture = fallback_fixture();
                        let cancellation = Cancellation::new();
                        cancellation.request();
                        let expected = TerminalState::Withheld {
                            reason: Withheld::Cancelled,
                        };

                        let result = TaskRunner::run(&fixture.runner, &fixture.task, &cancellation);

                        prop_assert_eq!(result.expect("withheld"), expected);
                        prop_assert!(fixture.runner.reports().expect("reports").is_empty());
                        prop_assert!(
                            fixture
                                .runner
                                .executor
                                .requests
                                .lock()
                                .expect("requests")
                                .is_empty()
                        );
                        prop_assert_eq!(
                            fs::symlink_metadata(&fixture.target)
                                .expect_err("cancelled target remains absent")
                                .kind(),
                            ErrorKind::NotFound
                        );
                        prop_assert_eq!(
                            fs::read_dir(fixture.root.path())
                                .expect("owned parent")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::new()
                        );
                    }
                    #[test]
                    fn preserves_refuses_a_preexisting_dependency_parent(_fixed in Just(())) {
                        let fixture = fallback_fixture();
                        fs::create_dir_all(&fixture.task_root).expect("preexisting task parent");
                        let expected = RunnerFailure::new(
                            FailureClass::Tooling,
                            &format!(
                                "the coverage directory {} could not be created: {}",
                                fixture.task_root.display(),
                                io::Error::from_raw_os_error(Errno::EXIST.raw_os_error())
                            ),
                        );

                        let result = TaskRunner::run(&fixture.runner, &fixture.task, &Cancellation::new());

                        prop_assert_eq!(result, Err(expected));
                        prop_assert!(fixture.runner.reports().expect("reports").is_empty());
                        prop_assert!(
                            fixture
                                .runner
                                .executor
                                .requests
                                .lock()
                                .expect("requests")
                                .is_empty()
                        );
                        prop_assert_eq!(
                            fs::symlink_metadata(&fixture.target)
                                .expect_err("refused target remains absent")
                                .kind(),
                            ErrorKind::NotFound
                        );
                        prop_assert!(
                            fs::symlink_metadata(&fixture.task_root)
                                .expect("existing parent kind")
                                .is_dir()
                        );
                        prop_assert_eq!(
                            fs::read_dir(&fixture.task_root)
                                .expect("existing parent")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::new()
                        );
                        prop_assert_eq!(
                            fs::read_dir(fixture.root.path())
                                .expect("owned parent")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::from([OsString::from("property")])
                        );
                    }
                    #[test]
                    fn preserves_keeps_cold_fallback_authoritative(_fixed in Just(())) {
                        let fixture = fallback_fixture();
                        let expected_requests = vec![fixture.expected_request.clone()];

                        let result = TaskRunner::run(&fixture.runner, &fixture.task, &Cancellation::new());

                        prop_assert_eq!(result.expect("cold coverage"), fixture.expected_state);
                        prop_assert_eq!(
                            fixture.runner.reports().expect("reports"),
                            fixture.expected_reports
                        );
                        prop_assert_eq!(
                            &*fixture.runner.executor.requests.lock().expect("requests"),
                            &expected_requests
                        );
                        prop_assert!(
                            fs::symlink_metadata(&fixture.target)
                                .expect("target kind")
                                .is_dir()
                        );
                        prop_assert_eq!(
                            fs::read_dir(&fixture.target)
                                .expect("cold target")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::new()
                        );
                        prop_assert!(
                            fs::symlink_metadata(&fixture.report)
                                .expect("report kind")
                                .is_file()
                        );
                        prop_assert_eq!(
                            fs::read(&fixture.report).expect("export"),
                            COVERED.as_bytes()
                        );
                        prop_assert_eq!(
                            fs::read_dir(fixture.report.parent().expect("report parent"))
                                .expect("reports")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::from([OsString::from("coverage.json")])
                        );
                        prop_assert_eq!(
                            fs::read_dir(&fixture.task_root)
                                .expect("task parent")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::from([OsString::from("target"), OsString::from("report")])
                        );
                        prop_assert_eq!(
                            fs::read_dir(fixture.root.path())
                                .expect("owned parent")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            BTreeSet::from([OsString::from("property")])
                        );
                    }
                }

                proptest! {
                    #![proptest_config(Config::with_cases(4))]

                    #[test]
                    fn preserves_every_scenario_in_each_generated_order(reverse in any::<bool>()) {
                        prop_assert_eq!(task_runner_scenario_matrix(reverse), 7);
                    }
                }
            }
        }
    }

    pub(super) mod task_report {
        /// The report `command` contract over generated child commands.
        mod command {
            use super::super::super::TaskReport;
            use proptest::prelude::{prop_assert_eq, proptest};
            use proptest::string::string_regex;
            use std::path::PathBuf;

            proptest! {
                #[test]
                fn preserves_every_generated_child_command(
                    expected in string_regex("[a-z][a-z0-9 -]{0,31}")
                        .expect("the command pattern must compile"),
                ) {
                    let report = TaskReport::new(
                        expected.clone(),
                        PathBuf::from("/owned/report/coverage.json"),
                        "fully covered".to_owned(),
                    );

                    let command = report.command();

                    prop_assert_eq!(command, expected);
                }
            }
        }

        /// The human report contract over generated task and report fields.
        mod human {
            use super::super::super::TaskReport;
            use super::super::super::tests::task;
            use proptest::prelude::{Just, Strategy, any, prop_assert_eq, prop_oneof, proptest};
            use proptest::string::string_regex;
            use std::path::PathBuf;

            /// The truthful source-level claim over singular and plural counts.
            fn claim() -> impl Strategy<Value = String> {
                prop_oneof![
                    Just(
                        "the coverage verdict is a source-level union over 1 generated function; \
                        it does not establish an individual verdict for any generated function, \
                        monomorphization, or instance"
                            .to_owned()
                    ),
                    (2..=8).prop_map(|count| format!(
                        "the coverage verdict is a source-level union over {count} generated \
                         functions; it does not establish an individual verdict for any generated \
                         function, monomorphization, or instance"
                    )),
                ]
            }

            proptest! {
                #[test]
                fn renders_every_generated_task_and_report_field(
                    unit in any::<bool>(),
                    command in string_regex("[a-z][a-z0-9 -]{0,31}")
                        .expect("the command pattern must compile"),
                    directory in string_regex("[a-z][a-z0-9]{0,15}")
                        .expect("the task-directory pattern must compile"),
                    summary in prop_oneof![
                        claim().prop_map(|claim| format!(
                            "{claim}\nevery enforced coverage item in the target's span executed\n"
                        )),
                        (
                            claim(),
                            string_regex("[a-z][a-z0-9_]{0,15}")
                                .expect("the source-file pattern must compile"),
                            1..=u16::from(u8::MAX),
                            prop_oneof![Just("line"), Just("region")],
                        )
                            .prop_map(|(claim, file, line, dimension)| format!(
                                "{claim}\n/workspace/src/{file}.rs:{line}:1-{line}:2 uncovered \
                                 {dimension} count=0\n"
                            )),
                    ],
                ) {
                    let task = task(unit);
                    let path = PathBuf::from(format!("/owned/{directory}/coverage.json"));
                    let report = TaskReport::new(
                        command.clone(),
                        path.clone(),
                        summary.clone(),
                    );
                    let expected = format!(
                        "rust-test-isolator: coverage task {}\n\
                         rust-test-isolator: coverage command {command}\n\
                         rust-test-isolator: coverage report {}\n\
                         {summary}",
                        task.id(),
                        path.display(),
                    );

                    let human = report.human(task.id());

                    prop_assert_eq!(human, expected);
                }
            }
        }

        /// The report `path` contract over generated task directories.
        mod path {
            use super::super::super::TaskReport;
            use proptest::prelude::{prop_assert_eq, proptest};
            use proptest::string::string_regex;
            use std::path::PathBuf;

            proptest! {
                #[test]
                fn preserves_every_generated_report_path(
                    task in string_regex("[a-z][a-z0-9]{0,15}")
                        .expect("the task-directory pattern must compile"),
                ) {
                    let expected = PathBuf::from(format!("/owned/{task}/coverage.json"));
                    let report = TaskReport::new(
                        "cargo llvm-cov".to_owned(),
                        expected.clone(),
                        "fully covered".to_owned(),
                    );

                    let path = report.path();

                    prop_assert_eq!(path, expected);
                }
            }
        }

        /// The report `summary` contract over every generated string.
        mod summary {
            use super::super::super::TaskReport;
            use proptest::prelude::{any, prop_assert_eq, proptest};
            use std::path::PathBuf;

            proptest! {
                #[test]
                fn preserves_every_generated_summary(expected in any::<String>()) {
                    let report = TaskReport::new(
                        "cargo llvm-cov".to_owned(),
                        PathBuf::from("/owned/report/coverage.json"),
                        expected.clone(),
                    );

                    let summary = report.summary();

                    prop_assert_eq!(summary, expected);
                }
            }
        }
    }

    /// The `execute_task` contract over every terminal scenario.
    mod execute_task {
        use super::super::tests::execute_task::scenario_matrix;
        use proptest::prelude::{any, prop_assert_eq, proptest};
        use proptest::test_runner::Config;

        proptest! {
            #![proptest_config(Config::with_cases(4))]

            #[test]
            fn preserves_every_scenario_in_each_generated_order(reverse in any::<bool>()) {
                prop_assert_eq!(scenario_matrix(reverse), 9);
            }
        }
    }

    /// The `verified_run` contract over every terminal scenario.
    mod verified_run {
        use super::super::tests::verified_run::scenario_matrix;
        use proptest::prelude::{any, prop_assert_eq, proptest};
        use proptest::test_runner::Config;

        proptest! {
            #![proptest_config(Config::with_cases(4))]

            #[test]
            fn preserves_every_scenario_in_each_generated_order(reverse in any::<bool>()) {
                prop_assert_eq!(scenario_matrix(reverse), 5);
            }
        }
    }

    /// The `run_arguments` contract.
    mod run_arguments {
        use super::super::run_arguments;
        use crate::model::function::PackageName;
        use crate::model::repository::{
            BuildConfiguration, FeatureSelection, Profile, TargetTriple,
        };
        use proptest::prelude::{prop_assert, prop_assert_eq, proptest};
        use proptest::string::string_regex;
        use std::path::PathBuf;

        proptest! {
            #[test]
            fn preserves_generated_axes_while_selecting_the_package_once(
                architecture in string_regex("[a-z]{2,8}").expect("the pattern must compile"),
                vendor in string_regex("[a-z]{2,8}").expect("the pattern must compile"),
                system in string_regex("[a-z]{2,8}").expect("the pattern must compile"),
                package in string_regex("[a-z][a-z0-9]{0,7}")
                    .expect("the pattern must compile"),
                test in string_regex("[a-z][a-z0-9_]{0,15}")
                    .expect("the pattern must compile"),
                report_name in string_regex("[a-z][a-z0-9]{0,7}")
                    .expect("the pattern must compile"),
            ) {
                let target = format!("{architecture}-{vendor}-{system}");
                let configuration = BuildConfiguration {
                    target: TargetTriple::parse(&target)
                        .expect("the generated target triple must parse"),
                    profile: Profile::Test,
                    features: FeatureSelection::Default,
                };
                let filter = format!("package(={package}) & test(={test})");
                let report = PathBuf::from(format!("/owned/{report_name}.json"));
                let nextest = PathBuf::from(format!("/owned/{report_name}.toml"));

                let selected = PackageName::parse(&package).expect("generated package");
                let arguments = run_arguments(&selected, &filter, &report, &configuration, &nextest);

                let package_positions: Vec<_> = arguments
                    .iter()
                    .enumerate()
                    .filter_map(|(position, argument)| {
                        (argument == "--package").then_some(position)
                    })
                    .collect();
                let nextest_position = arguments
                    .iter()
                    .position(|argument| argument == "nextest")
                    .expect("the driver subcommand must be present");
                let expected_target = ["--target".to_owned(), target];
                prop_assert_eq!(package_positions.len(), 1);
                prop_assert!(!arguments.iter().any(|argument| argument == "--workspace"));
                prop_assert!(arguments.windows(2).any(|pair| pair.first().is_some_and(|argument| argument == "--package") && pair.get(1) == Some(&package)));
                let package_position = package_positions
                    .first()
                    .copied()
                    .expect("the package selector must be present");
                prop_assert!(package_position < nextest_position);
                prop_assert_eq!(
                    arguments
                        .windows(2)
                        .find(|pair| pair.first().is_some_and(|argument| argument == "--target")),
                    Some(expected_target.as_slice())
                );
                prop_assert_eq!(arguments.last(), Some(&filter));
                prop_assert!(arguments.contains(&report.to_string_lossy().into_owned()));
                prop_assert!(arguments.contains(&nextest.to_string_lossy().into_owned()));
            }
        }
    }
}
