//! The default test adapter (ARCHITECTURE Section 10.1).
//!
//! One task runs the prevalidated union of its unit and property
//! contracts through cargo-nextest. The string filterset is never
//! trusted on its own: the adapter lists with it first, compares the
//! runner's matched set back to the intended `TestId` set, and only
//! then runs. A projection that does not round-trip fails the task
//! before any test executes.
//!
//! `--ignore-default-filter` is passed to both the list and the run,
//! because a repository default filter would otherwise remove a
//! required test from the run after the list already proved it
//! selected.
//!
//! Every child receives an invocation-owned `CARGO_TARGET_DIR` outside the
//! repository and the invocation's shared lock path, so no verification task
//! writes build artifacts into the checkout or resolves dependencies apart
//! from its siblings.
//!
//! The verdict reads the runner's own outcome rather than only its
//! exit code: the exactly-selected set is proven by the list
//! round-trip, so the run's exit distinguishes the three states the
//! runner reports — everything passed, nothing was selected, or tests
//! failed.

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
    reason = "items follow the adapter lifecycle from request to terminal state"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each adapter step is one named single-call helper so the run rules stay reviewable"
)]

use crate::contracts::inventory::{self, TestInventory};
use crate::contracts::nextest_result;
use crate::contracts::selection::{self, IGNORE_DEFAULT_FILTER, render, union, verify};
use crate::failure::FailureClass;
use crate::model::contract::TestId;
use crate::model::function::PackageName;
use crate::model::repository::{BuildConfiguration, Version};
use crate::model::task::{
    Diagnostic, ExternalCommand, FailedExit, MAX_STRUCTURED_CAPTURE_BYTES, Observation, Task,
    TaskFailure, TaskScope, TerminalState, Withheld,
};
use crate::process::{
    self, Cancellation, CancelledChild, ChildExecution, ChildRequest, ChildResult, Completion,
    Executor, StdoutCapture, cargo_environment, execute_cancellable,
};
use core::error;
use core::fmt;
use core::num::{NonZeroU8, NonZeroU32};
use std::fs::{self, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

/// The program every nextest invocation runs through.
pub const PROGRAM: &str = "cargo";

/// The exit code cargo-nextest uses when its filterset matched no
/// test at all.
pub const NO_TESTS_CODE: u8 = 4;

/// The environment opt-in cargo-nextest requires for structured run results.
pub const EXPERIMENTAL_RESULT_ENVIRONMENT: &str = "NEXTEST_EXPERIMENTAL_LIBTEST_JSON";

/// The value enabling cargo-nextest's structured run-result interface.
pub const EXPERIMENTAL_RESULT_ENABLED: &str = "1";

/// The generated nextest configuration file suffix.
pub(crate) const CONFIGURATION_FILE: &str = "rust-test-isolator-nextest.toml";

/// The invocation-owned nextest configuration path below one owned root.
#[inline]
#[must_use]
pub(crate) fn isolated_configuration_path(root: &Path) -> PathBuf {
    root.join(CONFIGURATION_FILE)
}

/// Creates one invocation-owned nextest configuration and store.
///
/// The explicit config file prevents repository or user nextest settings from
/// changing the contract run. Its absolute store path prevents nextest's
/// default `target/nextest` store from touching the workspace independently of
/// Cargo's target directory.
pub(crate) fn prepare_isolated_configuration(root: &Path) -> io::Result<PathBuf> {
    prepare_isolated_configuration_with(root, write_configuration)
}

/// Prepares one configuration through an injectable file writer.
fn prepare_isolated_configuration_with(
    root: &Path,
    write: impl FnOnce(&Path, &str) -> io::Result<()>,
) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let path = isolated_configuration_path(root);
    let store_path = root.join("rust-test-isolator-nextest-store");
    let store_value = toml::Value::String(store_path.to_string_lossy().into_owned());
    let rendered = format!("[store]\ndir = {store_value}\n");
    write(&path, &rendered)?;
    Ok(path)
}

/// Creates and writes one private configuration file.
fn write_configuration(path: &Path, rendered: &str) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    write_rendered(&mut file, rendered)
}

/// Writes one already-rendered configuration through an injectable writer.
fn write_rendered(writer: &mut impl io::Write, rendered: &str) -> io::Result<()> {
    writer.write_all(rendered.as_bytes())
}

/// An injectable projection from exact test identities to one filterset.
type SelectionRenderer<'renderer> =
    dyn FnMut(&[&TestId]) -> Result<String, selection::Error> + 'renderer;

/// One cancellable ordinary-child execution boundary.
type CancellableExecution<'execution> = dyn FnMut(
        &ChildRequest,
        &Cancellation,
    ) -> Result<ChildExecution<ChildResult, CancelledChild>, process::Error>
    + 'execution;

/// One executor-specific cancellable child seam for owner-local tests.
#[cfg(test)]
type TestCancellableExecution<E> =
    fn(
        &E,
        &ChildRequest,
        &Cancellation,
    ) -> Result<ChildExecution<ChildResult, CancelledChild>, process::Error>;

/// One failure while running a task's tests.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the adapter refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A child could not run.
    Child {
        /// The underlying process failure.
        source: process::Error,
    },
    /// The runner's inventory could not be read.
    Inventory {
        /// The underlying parsing failure.
        source: inventory::Error,
    },
    /// The runner's successful inventory output exceeded the
    /// structured-document capture bound.
    InventoryTruncated {
        /// The maximum number of retained bytes.
        limit: usize,
        /// The exact number of bytes the runner produced.
        total: u64,
    },
    /// The selection could not be projected or did not round-trip.
    Selection {
        /// The underlying projection failure.
        source: selection::Error,
    },
    /// The list step itself failed, so no selection could be proven.
    ListFailed {
        /// The rendered command.
        command: String,
        /// The runner's captured diagnostics.
        detail: String,
    },
    /// A child completed before a later list or selection projection refused.
    Observed {
        /// The exact post-child refusal.
        source: Box<Self>,
        /// The completed child's exact request and bounded streams.
        observation: Box<Observation>,
    },
    /// The task's scope is not a default-mode scope.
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
            Self::Observed { source, .. } => source.class(),
            Self::Child { source } => source.class(),
            Self::Inventory { source } => source.class(),
            Self::InventoryTruncated { .. } | Self::ListFailed { .. } => FailureClass::Tooling,
            Self::Selection { source } => source.class(),
            Self::ForeignScope { .. } => FailureClass::Internal,
        }
    }

    /// Retains the completed child that made this post-boundary refusal.
    fn observed(self, observation: Observation) -> Self {
        Self::Observed {
            source: Box::new(self),
            observation: Box::new(observation),
        }
    }

    /// The exact completed child retained by this refusal, if any.
    #[inline]
    #[must_use]
    pub(crate) fn observation(&self) -> Option<&Observation> {
        match self {
            Self::Observed { observation, .. } => Some(observation),
            Self::Child { .. }
            | Self::ForeignScope { .. }
            | Self::Inventory { .. }
            | Self::InventoryTruncated { .. }
            | Self::ListFailed { .. }
            | Self::Selection { .. } => None,
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Child { source } => write!(f, "{source}"),
            Self::Inventory { source } => write!(f, "{source}"),
            Self::InventoryTruncated { limit, total } => write!(
                f,
                "the nextest inventory exceeded its capture bound of {limit} bytes: produced {total} bytes"
            ),
            Self::Selection { source } => write!(f, "{source}"),
            Self::ListFailed { command, detail } => {
                write!(f, "{command} could not list the selection: {detail}")
            }
            Self::Observed { source, .. } => write!(f, "{source}"),
            Self::ForeignScope { mode } => {
                write!(f, "the default adapter cannot run a {mode} task")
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
            Self::Observed { source, .. } => Some(source),
            Self::Child { source } => Some(source),
            Self::Inventory { source } => Some(source),
            Self::Selection { source } => Some(source),
            Self::ListFailed { .. }
            | Self::ForeignScope { .. }
            | Self::InventoryTruncated { .. } => None,
        }
    }
}

impl From<process::Error> for Error {
    #[inline]
    fn from(source: process::Error) -> Self {
        Self::Child { source }
    }
}

impl From<inventory::Error> for Error {
    #[inline]
    fn from(source: inventory::Error) -> Self {
        Self::Inventory { source }
    }
}

impl From<selection::Error> for Error {
    #[inline]
    fn from(source: selection::Error) -> Self {
        Self::Selection { source }
    }
}

/// Where one task's children run and write.
#[expect(
    clippy::exhaustive_structs,
    reason = "the context is exactly the workspace, owned Cargo paths, effective build configuration, and runner pin: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// The selected package whose test binaries may be compiled.
    pub package: PackageName,
    /// The workspace directory the runner is invoked from.
    pub workspace: PathBuf,
    /// The invocation-owned Cargo target directory, outside the
    /// repository.
    pub target_directory: PathBuf,
    /// The invocation-owned lockfile shared by every Cargo child.
    pub lockfile: PathBuf,
    /// The invocation-owned nextest configuration and store authority.
    pub configuration_file: PathBuf,
    /// The effective Cargo axes every task must reproduce.
    pub configuration: BuildConfiguration,
    /// The pinned runner version whose schema is accepted.
    pub runner: Version,
}

impl Context {
    /// The environment every child receives.
    #[inline]
    #[must_use]
    pub fn environment(&self) -> Vec<(String, String)> {
        cargo_environment(&self.target_directory, &self.lockfile)
    }

    /// One child request in this context.
    #[inline]
    #[must_use]
    pub fn request(&self, mut arguments: Vec<String>) -> ChildRequest {
        arguments.retain(|argument| argument != "--workspace");
        arguments.extend(["--package".to_owned(), self.package.to_string()]);
        arguments.push("--config-file".to_owned());
        arguments.push(self.configuration_file.to_string_lossy().into_owned());
        arguments.push("--target-dir".to_owned());
        arguments.push(self.target_directory.to_string_lossy().into_owned());
        arguments.push("--target".to_owned());
        arguments.push(self.configuration.target.text().to_owned());
        arguments.push("--cargo-profile".to_owned());
        arguments.push(self.configuration.profile.name().to_owned());
        arguments.push("--locked".to_owned());
        ChildRequest {
            program: PROGRAM.to_owned(),
            arguments,
            directory: self.workspace.clone(),
            environment: self.environment(),
            stdout_capture: StdoutCapture::Diagnostic,
        }
    }
}

/// The argument vector that runs one rendered selection.
#[inline]
#[must_use]
pub fn run_arguments(filterset: &str) -> Vec<String> {
    vec![
        "nextest".to_owned(),
        "run".to_owned(),
        "--workspace".to_owned(),
        "--message-format".to_owned(),
        "libtest-json-plus".to_owned(),
        "--message-format-version".to_owned(),
        nextest_result::SUPPORTED_FORMAT.to_owned(),
        IGNORE_DEFAULT_FILTER.to_owned(),
        "--no-fail-fast".to_owned(),
        "-E".to_owned(),
        filterset.to_owned(),
    ]
}

/// One structured run request through the exact pinned output boundary.
fn run_request(context: &Context, filterset: &str) -> ChildRequest {
    let mut request = context.request(run_arguments(filterset));
    request.environment.push((
        EXPERIMENTAL_RESULT_ENVIRONMENT.to_owned(),
        EXPERIMENTAL_RESULT_ENABLED.to_owned(),
    ));
    request.stdout_capture = StdoutCapture::Structured;
    request
}

/// One affine result from a cancellable nextest listing.
///
/// Construction and exact cancellation evidence stay private. Public callers
/// can distinguish completion from cancellation and borrow the completed
/// inventory without gaining authority to fabricate a cancellation state.
///
/// The carrier is affine and cannot be duplicated:
///
/// ```compile_fail
/// use rust_test_isolator::adapters::nextest::CancellableListingExecution;
///
/// fn duplicate(execution: CancellableListingExecution) {
///     let _duplicate = execution.clone();
/// }
/// ```
///
/// Its private representation cannot be destructured by callers:
///
/// ```compile_fail
/// use rust_test_isolator::adapters::nextest::CancellableListingExecution;
///
/// fn unwrap(execution: CancellableListingExecution) {
///     let CancellableListingExecution(_private) = execution;
/// }
/// ```
#[derive(Debug)]
pub struct CancellableListingExecution(ChildExecution<ObservedInventory, CancelledChild>);

impl CancellableListingExecution {
    /// Whether cancellation prevented or stopped this exact listing.
    #[inline]
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self.0, ChildExecution::Cancelled(_))
    }

    /// The parsed inventory, absent only when cancellation won.
    #[inline]
    #[must_use]
    pub const fn completed(&self) -> Option<&TestInventory> {
        match &self.0 {
            ChildExecution::Completed(listing) => Some(&listing.inventory),
            ChildExecution::Cancelled(_cancelled) => None,
        }
    }

    /// Restores the exact private evidence carrier inside this module.
    #[inline]
    #[cfg(test)]
    fn into_execution(self) -> ChildExecution<ObservedInventory, CancelledChild> {
        self.0
    }
}

/// Lists exactly one rendered selection and parses the inventory.
///
/// # Errors
///
/// Returns an error when the child cannot run, the list exits
/// unsuccessfully, or the document is outside the proven schema.
#[inline]
pub fn list(
    executor: &dyn Executor,
    context: &Context,
    filterset: &str,
    cancellation: &Cancellation,
) -> Result<CancellableListingExecution, Error> {
    let mut execute = |request: &ChildRequest, cancellation_token: &Cancellation| {
        execute_cancellable(executor, request, cancellation_token)
    };
    list_cancellable(context, filterset, cancellation, &mut execute)
        .map(CancellableListingExecution)
}

/// Parses one completed listing child through the pinned inventory schema.
fn parse_list_result(
    context: &Context,
    request: &ChildRequest,
    result: ChildResult,
) -> Result<ObservedInventory, Error> {
    let ChildResult {
        completion,
        observation: raw_observation,
    } = result;
    let observation = raw_observation.with_command(ExternalCommand::new(
        request.program.clone(),
        request.arguments.clone(),
    ));
    match completion {
        Completion::Succeeded => {
            let document = observation.stdout();
            if document.is_truncated() {
                let total = document.total_bytes();
                return Err(Error::InventoryTruncated {
                    limit: MAX_STRUCTURED_CAPTURE_BYTES,
                    total,
                }
                .observed(observation));
            }
            match inventory::parse(document.retained(), &context.runner) {
                Ok(inventory) => Ok(ObservedInventory {
                    inventory,
                    observation,
                }),
                Err(source) => Err(Error::Inventory { source }.observed(observation)),
            }
        }
        Completion::Failed { .. } => {
            let detail = observation.stderr().retained().to_owned();
            Err(Error::ListFailed {
                command: request.rendered(),
                detail,
            }
            .observed(observation))
        }
    }
}

/// One parsed inventory inseparable from the child that supplied it.
#[derive(Debug)]
struct ObservedInventory {
    /// The exact parsed list document.
    inventory: TestInventory,
    /// The completed list child and exact request.
    observation: Observation,
}

/// Lists exactly one selection through an ordinary injected executor.
#[cfg(test)]
fn list_ordinary(
    executor: &dyn Executor,
    context: &Context,
    filterset: &str,
) -> Result<TestInventory, Error> {
    let request = ChildRequest {
        stdout_capture: StdoutCapture::Structured,
        ..context.request(selection::list_arguments(filterset).to_vec())
    };
    let result = executor.execute(&request)?;
    parse_list_result(context, &request, result).map(|listed| listed.inventory)
}

/// Runs one task's proven selection and reports its terminal state.
///
/// # Errors
///
/// Returns an error when the task is not a default-mode task, a child
/// cannot run, the list step fails, or the rendered selection does not
/// round-trip to the intended tests.
#[inline]
pub fn verified_run(
    executor: &dyn Executor,
    context: &Context,
    task: &Task,
    cancellation: &Cancellation,
) -> Result<TerminalState, Error> {
    let mut execute = |request: &ChildRequest, cancellation_token: &Cancellation| {
        execute_cancellable(executor, request, cancellation_token)
    };
    verified_run_with(context, task, cancellation, &mut render, &mut execute)
}

/// Runs one task through injectable selection and cancellable-child boundaries.
fn verified_run_with(
    context: &Context,
    task: &Task,
    cancellation: &Cancellation,
    project: &mut SelectionRenderer<'_>,
    execute: &mut CancellableExecution<'_>,
) -> Result<TerminalState, Error> {
    let intended: Vec<&TestId> = match task.scope() {
        TaskScope::TestUnit { unit } => unit.tests().collect(),
        TaskScope::TestUnitAndProperty { unit, property } => union(unit, property),
        TaskScope::CoverageUnit { .. }
        | TaskScope::CoverageProperty { .. }
        | TaskScope::MutationUnit { .. }
        | TaskScope::MutationProperty { .. } => {
            return Err(Error::ForeignScope {
                mode: task.mode().name(),
            });
        }
    };
    if cancellation.requested() {
        return Ok(cancelled());
    }
    let filterset = project(&intended)?;
    let ChildExecution::Completed(listed) =
        list_cancellable(context, &filterset, cancellation, execute)?
    else {
        return Ok(cancelled());
    };
    verify(&intended, &listed.inventory)
        .map_err(|source| Error::Selection { source }.observed(listed.observation))?;
    if cancellation.requested() {
        return Ok(cancelled());
    }
    let request = run_request(context, &filterset);
    let ChildExecution::Completed(result) = execute(&request, cancellation)? else {
        return Ok(cancelled());
    };
    Ok(terminal_state(
        &intended,
        &listed.inventory,
        &request,
        result,
    ))
}

/// Lists one admitted selection through the cancellable child boundary.
fn list_cancellable(
    context: &Context,
    filterset: &str,
    cancellation: &Cancellation,
    execute: &mut CancellableExecution<'_>,
) -> Result<ChildExecution<ObservedInventory, CancelledChild>, Error> {
    let mut request = context.request(selection::list_arguments(filterset).to_vec());
    request.stdout_capture = StdoutCapture::Structured;
    finish_cancellable_list(context, &request, execute(&request, cancellation))
}

/// Projects one attempted cancellable listing into inventory or cancellation.
#[expect(
    clippy::return_and_then,
    reason = "the success closure is the observable cancellable-list projection"
)]
fn finish_cancellable_list(
    context: &Context,
    request: &ChildRequest,
    execution: Result<ChildExecution<ChildResult, CancelledChild>, process::Error>,
) -> Result<ChildExecution<ObservedInventory, CancelledChild>, Error> {
    execution
        .map_err(Error::from)
        .and_then(|attempt| match attempt {
            ChildExecution::Completed(result) => {
                parse_list_result(context, request, result).map(ChildExecution::Completed)
            }
            ChildExecution::Cancelled(cancelled) => Ok(ChildExecution::Cancelled(cancelled)),
        })
}

/// Lists through one executor-specific cancellation seam in owner-local tests.
#[cfg(test)]
fn list_with<E>(
    executor: &E,
    context: &Context,
    filterset: &str,
    cancellation: &Cancellation,
    execute_fn: TestCancellableExecution<E>,
) -> Result<CancellableListingExecution, Error> {
    let mut execute =
        |request: &ChildRequest, token: &Cancellation| execute_fn(executor, request, token);
    list_cancellable(context, filterset, cancellation, &mut execute)
        .map(CancellableListingExecution)
}

/// The terminal state of a task cancelled before it started a child.
const fn cancelled() -> TerminalState {
    TerminalState::Withheld {
        reason: Withheld::Cancelled,
    }
}

/// The terminal state one fully accounted completed run reports.
fn terminal_state(
    intended: &[&TestId],
    inventory: &TestInventory,
    request: &ChildRequest,
    result: ChildResult,
) -> TerminalState {
    let ChildResult {
        completion,
        observation: raw_observation,
    } = result;
    let observation = raw_observation.with_command(ExternalCommand::new(
        request.program.clone(),
        request.arguments.clone(),
    ));
    if matches!(completion, Completion::Failed { exit } if is_no_tests(exit)) {
        return TerminalState::Failed {
            observation,
            failure: TaskFailure::ZeroTestsSelected,
        };
    }
    let document = observation.stdout();
    if document.is_truncated() {
        let total = document.total_bytes();
        return result_refusal(
            observation,
            &format!(
                "the nextest result stream exceeded its capture bound of \
                 {MAX_STRUCTURED_CAPTURE_BYTES} bytes: produced {total} bytes"
            ),
        );
    }
    let report = match nextest_result::parse(document.retained(), intended, inventory) {
        Ok(report) => report,
        Err(error) => return result_refusal(observation, &error.to_string()),
    };
    match completion {
        Completion::Succeeded if report.failed() > 0 => result_refusal(
            observation,
            &format!(
                "nextest exited successfully after reporting {} failed selected tests",
                report.failed()
            ),
        ),
        Completion::Succeeded if report.skipped_nonzero().is_some() => {
            let count = report.skipped_nonzero().unwrap_or(NonZeroU32::MAX);
            TerminalState::Failed {
                observation,
                failure: TaskFailure::SkippedRequiredTests { count },
            }
        }
        Completion::Succeeded => TerminalState::Passed { observation },
        Completion::Failed { exit } => TerminalState::Failed {
            observation,
            failure: failure_of(exit),
        },
    }
}

/// One observed runner-result refusal retained as a failed task.
fn result_refusal(observation: Observation, detail: &str) -> TerminalState {
    TerminalState::Failed {
        observation,
        failure: TaskFailure::RunnerFailure {
            class: FailureClass::Tooling,
            detail: Diagnostic::bounded(detail),
        },
    }
}

/// Whether one failed exit is nextest's exact zero-selection result.
fn is_no_tests(exit: FailedExit) -> bool {
    matches!(exit, FailedExit::Code { code } if code == no_tests())
}

/// The typed failure one unsuccessful runner exit names.
const fn failure_of(exit: FailedExit) -> TaskFailure {
    TaskFailure::ChildExit { exit }
}

/// The runner's zero-match exit code, as a non-zero value.
fn no_tests() -> NonZeroU8 {
    NonZeroU8::new(NO_TESTS_CODE).unwrap_or(NonZeroU8::MAX)
}

#[cfg(test)]
/// Adapter tests: the mandatory flags, the round-trip that gates
/// execution, and the terminal state each runner exit produces,
/// grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use super::Context;
    use crate::contracts::inventory::SUPPORTED_RUNNER;
    use crate::model::contract::{BinaryKind, RunnerBinaryId, TestBinaryId};
    use crate::model::contract::{ContractPrefix, ContractSet, Property, TestId, TestName, Unit};
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier, ModulePath,
        Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::{
        BuildConfiguration, FeatureSelection, Profile, RepositoryPath, TargetTriple, Version,
    };
    use crate::model::task::{Capture, Observation, Task, TaskScope};
    use crate::process::{
        CancellableChildExecution, Cancellation, CancelledChild, ChildExecution, ChildRequest,
        ChildResult, Completion, Error as ProcessError, Executor, default_execute_cancellable,
    };
    use core::cell::RefCell;
    use core::fmt;
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use tempfile::tempdir;

    /// The pinned runner version.
    fn runner() -> Version {
        Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse")
    }

    /// The context every test runs in.
    pub(super) fn context() -> Context {
        Context {
            package: PackageName::parse("alpha").expect("package"),
            workspace: PathBuf::from("/workspace"),
            target_directory: PathBuf::from("/owned/target"),
            lockfile: PathBuf::from("/owned/Cargo.lock"),
            configuration_file: PathBuf::from("/owned/task-nextest.toml"),
            configuration: BuildConfiguration {
                target: TargetTriple::parse("x86_64-unknown-linux-gnu")
                    .expect("the target must parse"),
                profile: Profile::Test,
                features: FeatureSelection::Default,
            },
            runner: runner(),
        }
    }

    mod context {
        mod request {
            use super::super::super::run_arguments;
            use super::super::context as fixture_context;
            use crate::contracts::selection::list_arguments;
            use crate::process::StdoutCapture;
            use std::path::Path;

            #[test]
            fn scopes_both_commands_without_changing_the_exact_filter_or_owned_inputs() {
                let context = fixture_context();
                for arguments in [
                    Vec::from(list_arguments("test(=selected)")),
                    run_arguments("test(=selected)"),
                ] {
                    let request = context.request(arguments);
                    assert_eq!(request.program, "cargo");
                    assert_eq!(request.directory, Path::new("/workspace"));
                    assert_eq!(request.stdout_capture, StdoutCapture::Diagnostic);
                    assert!(!request.arguments.iter().any(|value| value == "--workspace"));
                    for pair in [
                        ["--package", "alpha"],
                        ["-E", "test(=selected)"],
                        ["--target-dir", "/owned/target"],
                        ["--config-file", "/owned/task-nextest.toml"],
                        ["--target", "x86_64-unknown-linux-gnu"],
                        ["--cargo-profile", "test"],
                    ] {
                        assert!(request.arguments.windows(2).any(|values| values == pair));
                    }
                    assert_eq!(
                        request.arguments.last().map(String::as_str),
                        Some("--locked")
                    );
                    assert_eq!(request.environment, context.environment());
                }
            }
        }
    }

    mod prepare_isolated_configuration {
        use super::{fs, io, tempdir};
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;

        /// A writer that deterministically refuses the first byte.
        struct RefusingWriter;

        #[expect(
            clippy::missing_trait_methods,
            reason = "the refusal fixture needs only the required writer operations"
        )]
        impl io::Write for RefusingWriter {
            fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("injected write refusal"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        #[test]
        fn creates_one_private_config_with_an_owned_absolute_store() {
            let root = tempdir().expect("the owned root must build");

            let path = super::super::prepare_isolated_configuration(root.path())
                .expect("the isolated configuration must build");
            let document: toml::Value = toml::from_str(
                &fs::read_to_string(&path).expect("the configuration must remain readable"),
            )
            .expect("the generated configuration must parse");

            assert_eq!(
                document
                    .get("store")
                    .and_then(|store| store.get("dir"))
                    .and_then(toml::Value::as_str),
                Some(
                    root.path()
                        .join("rust-test-isolator-nextest-store")
                        .to_string_lossy()
                        .as_ref()
                )
            );
            #[cfg(unix)]
            assert_eq!(
                fs::metadata(&path)
                    .expect("the configuration metadata must read")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );

            let duplicate = super::super::prepare_isolated_configuration(root.path())
                .expect_err("the isolated configuration must be created once");
            assert_eq!(duplicate.kind(), io::ErrorKind::AlreadyExists);
        }

        #[test]
        fn retains_directory_and_write_refusals() {
            let root = tempdir().expect("the parent root must build");
            let file = root.path().join("not-a-directory");
            fs::write(&file, b"occupied").expect("the file fixture must write");

            let directory = super::super::prepare_isolated_configuration(&file)
                .expect_err("a file cannot become the configuration root");
            let write = super::super::write_rendered(&mut RefusingWriter, "configuration")
                .expect_err("the injected writer must refuse");
            let injected = super::super::prepare_isolated_configuration_with(
                &root.path().join("injected"),
                |_path, _rendered| Err(io::Error::other("injected configuration refusal")),
            )
            .expect_err("the injected configuration writer must refuse");

            assert_eq!(directory.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(write.to_string(), "injected write refusal");
            assert_eq!(injected.to_string(), "injected configuration refusal");
        }
    }

    /// An executor replaying injected results in order.
    pub(super) struct Replay {
        /// The results to return, in order.
        results: RefCell<Vec<Result<ChildResult, ProcessError>>>,
        /// Every request the adapter issued.
        requests: RefCell<Vec<ChildRequest>>,
        /// The zero-based admitted child that observes cancellation.
        cancel_at: Option<usize>,
    }

    impl fmt::Debug for Replay {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Replay")
        }
    }

    impl Replay {
        /// A replaying executor over the given results.
        pub(super) fn new(results: Vec<Result<ChildResult, ProcessError>>) -> Self {
            Self {
                results: RefCell::new(results),
                requests: RefCell::new(Vec::new()),
                cancel_at: None,
            }
        }

        /// A replay whose named admitted child is cancelled after reaping.
        fn cancelling(results: Vec<Result<ChildResult, ProcessError>>, cancel_at: usize) -> Self {
            Self {
                results: RefCell::new(results),
                requests: RefCell::new(Vec::new()),
                cancel_at: Some(cancel_at),
            }
        }

        /// Executes through the injected cancellable boundary.
        fn cancel_execution(
            &self,
            request: &ChildRequest,
            cancellation: &Cancellation,
        ) -> Result<ChildExecution<ChildResult, CancelledChild>, ProcessError> {
            let index = self.requests.borrow().len();
            if self.cancel_at != Some(index) {
                return self.execute(request).map(ChildExecution::Completed);
            }
            self.requests.borrow_mut().push(request.clone());
            let mut results = self.results.borrow_mut();
            let child = if results.is_empty() {
                return Err(ProcessError::Spawn {
                    command: request.rendered(),
                    detail: "the replay ran out of cancellation evidence".to_owned(),
                });
            } else {
                results.remove(0)?
            };
            cancellation.request();
            Ok(ChildExecution::Cancelled(
                CancelledChild::started_and_reaped(request.clone(), child, cancellation)
                    .expect("the injected cancellation must be requested"),
            ))
        }
    }

    impl Executor for Replay {
        fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
            self.requests.borrow_mut().push(request.clone());
            let mut results = self.results.borrow_mut();
            if results.is_empty() {
                return Err(ProcessError::Spawn {
                    command: request.rendered(),
                    detail: "the replay ran out of results".to_owned(),
                });
            }
            results.remove(0)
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

    /// One child result with the given stdout and completion.
    pub(super) fn result(stdout: &str, completion: Completion) -> ChildResult {
        let total = u64::try_from(stdout.len()).expect("the length must convert");
        ChildResult {
            completion,
            observation: Observation::captured(
                Capture::new(stdout, total).expect("the capture must build"),
                Capture::new("", 0).expect("the capture must build"),
            ),
        }
    }

    /// The task every test runs.
    pub(super) fn task() -> Task {
        task_with_property(true)
    }

    /// One unit-only task over the same target.
    fn unit_task() -> Task {
        task_with_property(false)
    }

    /// Builds the common task fixture with the requested contract classes.
    fn task_with_property(include_property: bool) -> Task {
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
        let unit = ContractSet::<Unit>::new(
            key.clone(),
            ContractPrefix::new(ModulePath::default(), key.name.clone()),
            vec![test_id("tests::double::doubles_two")],
        )
        .expect("the unit contract must build");
        let scope = if include_property {
            let property = ContractSet::<Property>::new(
                key.clone(),
                ContractPrefix::new(ModulePath::default(), key.name),
                vec![test_id("proptests::double::holds")],
            )
            .expect("the property contract must build");
            TaskScope::TestUnitAndProperty { unit, property }
        } else {
            TaskScope::TestUnit { unit }
        };
        Task::new(target, scope).expect("the task must build")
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

    /// A list document matching exactly the task's two tests.
    pub(super) fn matching_list() -> String {
        r#"{"test-count":2,"rust-suites":{"alpha":{"package-name":"alpha","binary-id":"alpha",
        "binary-name":"alpha","kind":"lib","status":"listed","testcases":{
        "tests::double::doubles_two":{"ignored":false,"filter-match":{"status":"matches"}},
        "proptests::double::holds":{"ignored":false,"filter-match":{"status":"matches"}}}}}}"#
            .to_owned()
    }

    /// The matching list plus one ignored mismatch in the selected binary.
    pub(super) fn matching_list_with_filtered_ignored() -> String {
        r#"{"test-count":3,"rust-suites":{"alpha":{"package-name":"alpha","binary-id":"alpha",
        "binary-name":"alpha","kind":"lib","status":"listed","testcases":{
        "tests::double::doubles_two":{"ignored":false,"filter-match":{"status":"matches"}},
        "proptests::double::holds":{"ignored":false,"filter-match":{"status":"matches"}},
        "tests::isolated::child":{"ignored":true,"filter-match":{"status":"mismatch","reason":"ignored"}}}}}}"#
            .to_owned()
    }

    /// The matching selection plus one ignored mismatch in another binary.
    pub(super) fn matching_list_with_foreign_filtered_ignored() -> String {
        r#"{"test-count":3,"rust-suites":{"alpha":{"package-name":"alpha","binary-id":"alpha",
        "binary-name":"alpha","kind":"lib","status":"listed","testcases":{
        "tests::double::doubles_two":{"ignored":false,"filter-match":{"status":"matches"}},
        "proptests::double::holds":{"ignored":false,"filter-match":{"status":"matches"}}}},
        "beta":{"package-name":"beta","binary-id":"beta","binary-name":"beta","kind":"lib",
        "status":"listed","testcases":{"tests::isolated::child":{"ignored":true,
        "filter-match":{"status":"mismatch","reason":"ignored"}}}}}}"#
            .to_owned()
    }

    /// A complete pinned result stream matching exactly the task's two tests.
    pub(super) fn matching_run() -> String {
        [
            r#"{"type":"suite","event":"started","test_count":2,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::doubles_two"}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$proptests::double::holds"}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::doubles_two","exec_time":0.01}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$proptests::double::holds","exec_time":0.02}"#,
            r#"{"type":"suite","event":"ok","passed":2,"failed":0,"ignored":0,"measured":0,"filtered_out":3,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
        ]
        .join("\n")
    }

    /// A list document matching the unit-only task.
    fn matching_unit_list() -> String {
        r#"{"test-count":1,"rust-suites":{"alpha":{"package-name":"alpha","binary-id":"alpha",
        "binary-name":"alpha","kind":"lib","status":"listed","testcases":{
        "tests::double::doubles_two":{"ignored":false,"filter-match":{"status":"matches"}}}}}}"#
            .to_owned()
    }

    /// A complete result stream matching the unit-only task.
    fn matching_unit_run() -> String {
        [
            r#"{"type":"suite","event":"started","test_count":1,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::doubles_two"}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::doubles_two","exec_time":0.01}"#,
            r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0,"exec_time":0.01,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
        ]
        .join("\n")
    }

    /// A passing selected run interleaved with a filtered ignored lifecycle.
    pub(super) fn matching_run_with_filtered_ignored() -> String {
        [
            r#"{"type":"suite","event":"started","test_count":3,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::isolated::child"}"#,
            r#"{"type":"suite","event":"ok","passed":0,"failed":0,"ignored":1,"measured":0,"filtered_out":2,"exec_time":0.0,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            r#"{"type":"suite","event":"started","test_count":3,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::isolated::child"}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::doubles_two"}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$proptests::double::holds"}"#,
            r#"{"type":"test","event":"ignored","name":"alpha::alpha$tests::isolated::child"}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::doubles_two","exec_time":0.01}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$proptests::double::holds","exec_time":0.02}"#,
            r#"{"type":"suite","event":"ok","passed":2,"failed":0,"ignored":1,"measured":0,"filtered_out":0,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
        ]
        .join("\n")
    }

    /// A passing selected run containing noise from another binary.
    pub(super) fn matching_run_with_foreign_filtered_ignored() -> String {
        matching_run().replacen(
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::doubles_two"}"#,
            concat!(
                r#"{"type":"test","event":"started","name":"beta::beta$tests::isolated::child"}"#,
                "\n",
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::doubles_two"}"#,
            ),
            1,
        )
    }

    /// A complete pinned result stream with one selected test failure.
    fn failing_run() -> String {
        [
            r#"{"type":"suite","event":"started","test_count":2,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::doubles_two"}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$proptests::double::holds"}"#,
            r#"{"type":"test","event":"failed","name":"alpha::alpha$tests::double::doubles_two","exec_time":0.01,"stdout":"assertion failed"}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$proptests::double::holds","exec_time":0.02}"#,
            r#"{"type":"suite","event":"failed","passed":1,"failed":1,"ignored":0,"measured":0,"filtered_out":3,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
        ]
        .join("\n")
    }

    /// A complete pinned result stream with one selected ignored test.
    fn skipped_run() -> String {
        [
            r#"{"type":"suite","event":"started","test_count":2,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::doubles_two"}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$proptests::double::holds"}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::doubles_two","exec_time":0.01}"#,
            r#"{"type":"test","event":"ignored","name":"alpha::alpha$proptests::double::holds"}"#,
            r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":1,"measured":0,"filtered_out":3,"exec_time":0.01,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
        ]
        .join("\n")
    }

    mod run_arguments {
        use super::super::{IGNORE_DEFAULT_FILTER, run_arguments};

        #[test]
        fn selects_the_workspace_and_structured_result_contract() {
            let arguments = run_arguments("package(=alpha) & test(=tests::double::works)");

            assert!(arguments.contains(&"--workspace".to_owned()));
            assert!(arguments.contains(&IGNORE_DEFAULT_FILTER.to_owned()));
            assert!(
                arguments
                    .windows(2)
                    .any(|pair| pair == ["--message-format", "libtest-json-plus"])
            );
        }
    }

    mod boundary_contract {
        use crate::adapters::nextest::Error;
        use crate::contracts::{inventory, selection};
        use crate::failure::FailureClass;
        use crate::process;
        use core::error::Error as _;

        #[test]
        fn errors_retain_their_classes_sources_and_renderings() {
            let errors = [
                Error::from(process::Error::Spawn {
                    command: "cargo".to_owned(),
                    detail: "absent".to_owned(),
                }),
                Error::from(inventory::Error::Schema {
                    detail: "broken".to_owned(),
                }),
                Error::InventoryTruncated {
                    limit: 10,
                    total: 20,
                },
                Error::from(selection::Error::EmptySelection),
                Error::ListFailed {
                    command: "cargo nextest list".to_owned(),
                    detail: "failed".to_owned(),
                },
                Error::ForeignScope { mode: "coverage" },
            ];
            let classes = [
                FailureClass::Tooling,
                FailureClass::Tooling,
                FailureClass::Tooling,
                FailureClass::Contract,
                FailureClass::Tooling,
                FailureClass::Internal,
            ];
            for (position, (error, class)) in errors.into_iter().zip(classes).enumerate() {
                assert_eq!(error.class(), class);
                assert_eq!(error.source().is_some(), position < 2 || position == 3);
                assert!(!error.to_string().is_empty());
            }
        }
    }

    mod list {
        use super::super::{Error, list, list_ordinary, list_with};
        use super::{
            Capture, ChildExecution, ChildResult, Completion, Observation, Replay, context,
            matching_list, result,
        };
        use crate::contracts::selection;
        use crate::model::task::{ExternalCommand, FailedExit, MAX_CAPTURE_BYTES};
        use crate::process::{Cancellation, ChildRequest, Error as ProcessError, StdoutCapture};
        use core::error::Error as _;
        use core::num::NonZeroU8;

        /// The exact structured-list request for one filterset.
        fn expected_request(filterset: &str) -> ChildRequest {
            ChildRequest {
                stdout_capture: StdoutCapture::Structured,
                ..context().request(selection::list_arguments(filterset).to_vec())
            }
        }

        #[test]
        fn exposes_the_affine_cancellable_listing_boundary() {
            let executor = Replay::new(vec![Ok(super::result(
                &matching_list(),
                Completion::Succeeded,
            ))]);
            let cancellation = Cancellation::new();

            let execution = list(&executor, &context(), "all()", &cancellation)
                .expect("the complete structured document must parse");

            assert!(!execution.is_cancelled());
            assert_eq!(
                execution
                    .completed()
                    .expect("the completed listing must be retained")
                    .entries()
                    .len(),
                2
            );
            assert_eq!(executor.requests.borrow().len(), 1);
        }

        #[test]
        fn retains_a_prestart_cancellation_without_spawning_or_parsing() {
            let executor = Replay::new(Vec::new());
            let cancellation = Cancellation::new();
            cancellation.request();

            let execution = list(&executor, &context(), "invalid(", &cancellation)
                .expect("prestart cancellation must retain evidence");

            assert!(execution.is_cancelled());
            assert!(execution.completed().is_none());
            assert!(matches!(&execution.0, ChildExecution::Cancelled(_evidence)));
            let ChildExecution::Cancelled(evidence) = execution.into_execution() else {
                return;
            };
            assert_eq!(evidence.request(), &expected_request("invalid("));
            assert_eq!(evidence.child(), None);
            assert!(executor.requests.borrow().is_empty());
        }

        #[test]
        fn retains_an_admitted_reaped_cancellation_without_parsing() {
            let child = result("not valid JSON", Completion::Succeeded);
            let executor = Replay::cancelling(vec![Ok(child.clone())], 0);
            let cancellation = Cancellation::new();

            let execution = list_with(
                &executor,
                &context(),
                "all()",
                &cancellation,
                Replay::cancel_execution,
            )
            .expect("admitted cancellation must retain evidence");

            assert!(execution.is_cancelled());
            assert!(execution.completed().is_none());
            assert!(matches!(&execution.0, ChildExecution::Cancelled(_evidence)));
            let ChildExecution::Cancelled(evidence) = execution.into_execution() else {
                return;
            };
            assert_eq!(evidence.request(), &expected_request("all()"));
            assert_eq!(evidence.child(), Some(&child));
            assert_eq!(
                executor.requests.borrow().as_slice(),
                [expected_request("all()")]
            );
            assert!(cancellation.requested());
        }

        #[test]
        fn preserves_an_exact_process_refusal_without_cancelling() {
            let source = ProcessError::Spawn {
                command: expected_request("all()").rendered(),
                detail: "injected spawn refusal".to_owned(),
            };
            let executor = Replay::new(vec![Err(source.clone())]);
            let cancellation = Cancellation::new();

            let error = list(&executor, &context(), "all()", &cancellation)
                .expect_err("a process refusal must remain authoritative");

            assert_eq!(error, Error::Child { source });
            assert_eq!(
                executor.requests.borrow().as_slice(),
                [expected_request("all()")]
            );
            assert!(!cancellation.requested());
        }

        #[test]
        fn reports_a_truncated_inventory_before_parsing_it() {
            let result = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::captured(
                    Capture::new("{}", 70_000).expect("the truncated capture must build"),
                    Capture::empty(),
                ),
            };
            let executor = Replay::new(vec![Ok(result)]);

            let error = list(&executor, &context(), "all()", &Cancellation::new())
                .expect_err("a truncated inventory must refuse before parsing");

            assert!(
                error
                    .to_string()
                    .contains("inventory exceeded its capture bound"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn parses_a_complete_inventory_larger_than_the_diagnostic_bound() {
            let mut document = matching_list();
            document.push_str(&" ".repeat(MAX_CAPTURE_BYTES));
            let total = u64::try_from(document.len()).expect("the length must convert");
            let result = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::captured(
                    Capture::structured(&document, total)
                        .expect("the structured capture must build"),
                    Capture::empty(),
                ),
            };
            let executor = Replay::new(vec![Ok(result)]);

            let execution = list(&executor, &context(), "all()", &Cancellation::new())
                .expect("the complete structured document must parse");
            let inventory = execution
                .completed()
                .expect("the listing must complete naturally");

            assert_eq!(inventory.entries().len(), 2);
        }

        #[test]
        fn retains_a_child_execution_failure() {
            let executor = Replay::new(vec![Err(ProcessError::Spawn {
                command: "cargo".to_owned(),
                detail: "injected".to_owned(),
            })]);

            let error = list_ordinary(&executor, &context(), "all()")
                .expect_err("a child failure must propagate");

            assert!(matches!(error, Error::Child { .. }));
        }

        #[test]
        fn retains_an_unsuccessful_listing_result() {
            let executor = Replay::new(vec![Ok(result(
                "",
                Completion::Failed {
                    exit: FailedExit::Code {
                        code: NonZeroU8::MIN,
                    },
                },
            ))]);

            let error = list_ordinary(&executor, &context(), "all()")
                .expect_err("an unsuccessful listing must refuse");

            assert!(matches!(
                error,
                Error::Observed { source, .. } if matches!(*source, Error::ListFailed { .. })
            ));
        }

        #[test]
        fn refuses_an_invalid_inventory_document() {
            let executor = Replay::new(vec![Ok(result("not json", Completion::Succeeded))]);

            let error = list_ordinary(&executor, &context(), "all()")
                .expect_err("an invalid inventory must refuse");

            assert!(matches!(
                &error,
                Error::Observed { source, .. } if matches!(**source, Error::Inventory { .. })
            ));
            assert_eq!(
                error
                    .observation()
                    .and_then(Observation::command)
                    .map(ExternalCommand::program),
                Some("cargo")
            );
            assert!(error.source().is_some());
        }
    }

    pub(in crate::adapters::nextest) mod verified_run {
        use super::super::{
            EXPERIMENTAL_RESULT_ENABLED, EXPERIMENTAL_RESULT_ENVIRONMENT, Error, verified_run,
            verified_run_with,
        };
        use super::{
            Replay, context, failing_run, matching_list, matching_list_with_filtered_ignored,
            matching_list_with_foreign_filtered_ignored, matching_run,
            matching_run_with_filtered_ignored, matching_run_with_foreign_filtered_ignored,
            matching_unit_list, matching_unit_run, result, skipped_run, task, unit_task,
        };
        use crate::contracts::selection;
        use crate::model::contract::TestId;
        use crate::model::task::{
            Capture, ExternalCommand, FailedExit, Observation, Task, TaskFailure, TaskScope,
            TerminalState, Withheld,
        };
        use crate::process::{
            CancellableChildExecution, Cancellation, ChildRequest, ChildResult, Completion,
            Error as ProcessError, Executor, StdoutCapture, default_execute_cancellable,
        };
        use core::num::{NonZeroU8, NonZeroU32};

        /// Exercises every exact runner scenario in either stable order.
        pub(in crate::adapters::nextest) fn scenario_matrix(reverse: bool) -> usize {
            let mut scenarios: [fn(); 28] = [
                passes_when_the_selection_round_trips_and_the_run_succeeds,
                passes_a_unit_only_task,
                passes_with_inventory_proven_filtered_ignored_result_events,
                refuses_filtered_ignored_events_without_the_ignored_flag,
                refuses_filtered_ignored_events_with_other_mismatch_reasons,
                refuses_filtered_ignored_events_from_another_binary,
                ignores_filtered_ignored_inventory_from_another_binary,
                requests_the_pinned_structured_result_boundary,
                fails_the_task_when_a_required_test_is_skipped,
                fails_the_task_when_the_runner_result_is_unparseable,
                fails_the_task_when_successful_exit_disagrees_with_failed_results,
                fails_the_task_when_the_runner_result_is_truncated,
                cancels_before_starting_the_list_child,
                cancels_after_listing_without_starting_the_run_child,
                lists_before_running,
                passes_the_default_filter_override_to_both_children,
                selects_the_task_package_for_both_children,
                gives_every_child_the_owned_target_directory,
                fails_the_task_when_the_runner_reports_no_selected_test,
                fails_the_task_when_a_selected_test_fails,
                refuses_a_selection_that_does_not_round_trip,
                refuses_when_the_list_step_fails,
                never_runs_tests_when_the_list_step_fails,
                refuses_a_foreign_task_scope,
                retains_a_run_child_failure,
                retains_a_selection_rendering_failure,
                withholds_an_admitted_list_cancelled_after_constructive_reap,
                withholds_an_admitted_run_cancelled_after_constructive_reap,
            ];
            if reverse {
                scenarios.reverse();
            }
            let count = scenarios.len();
            for scenario in scenarios {
                scenario();
            }
            count
        }

        /// A replay that requests cancellation after its first child.
        #[derive(Debug)]
        struct CancelsAfterChild<'cancellation> {
            /// The underlying deterministic child replay.
            replay: Replay,
            /// The cancellation shared with the adapter.
            cancellation: &'cancellation Cancellation,
        }

        impl Executor for CancelsAfterChild<'_> {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                let result = self.replay.execute(request);
                self.cancellation.request();
                result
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

        #[test]
        fn passes_when_the_selection_round_trips_and_the_run_succeeds() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result(&matching_run(), Completion::Succeeded)),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the task must run");

            assert!(
                matches!(state, TerminalState::Passed { .. }),
                "unexpected state: {state:?}"
            );
        }

        #[test]
        fn passes_a_unit_only_task() {
            let executor = Replay::new(vec![
                Ok(result(&matching_unit_list(), Completion::Succeeded)),
                Ok(result(&matching_unit_run(), Completion::Succeeded)),
            ]);

            let state = verified_run(&executor, &context(), &unit_task(), &Cancellation::new())
                .expect("the unit-only task must run");

            assert!(matches!(state, TerminalState::Passed { .. }));
        }

        #[test]
        fn passes_with_inventory_proven_filtered_ignored_result_events() {
            let executor = Replay::new(vec![
                Ok(result(
                    &matching_list_with_filtered_ignored(),
                    Completion::Succeeded,
                )),
                Ok(result(
                    &matching_run_with_filtered_ignored(),
                    Completion::Succeeded,
                )),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the task must run");

            assert!(
                matches!(state, TerminalState::Passed { .. }),
                "unexpected state: {state:?}"
            );
        }

        #[test]
        fn refuses_filtered_ignored_events_without_the_ignored_flag() {
            let list = matching_list_with_filtered_ignored().replace(
                r#""tests::isolated::child":{"ignored":true"#,
                r#""tests::isolated::child":{"ignored":false"#,
            );
            let executor = Replay::new(vec![
                Ok(result(&list, Completion::Succeeded)),
                Ok(result(
                    &matching_run_with_filtered_ignored(),
                    Completion::Succeeded,
                )),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the observed unproven noise must become a task failure");

            assert!(matches!(
                state,
                TerminalState::Failed {
                    failure: TaskFailure::RunnerFailure { .. },
                    ..
                }
            ));
        }

        #[test]
        fn refuses_filtered_ignored_events_with_other_mismatch_reasons() {
            for reason in ["expression", "default-filter"] {
                let list = matching_list_with_filtered_ignored()
                    .replace(r#""reason":"ignored""#, &format!(r#""reason":"{reason}""#));
                let executor = Replay::new(vec![
                    Ok(result(&list, Completion::Succeeded)),
                    Ok(result(
                        &matching_run_with_filtered_ignored(),
                        Completion::Succeeded,
                    )),
                ]);

                let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                    .expect("the observed unproven noise must become a task failure");

                assert!(matches!(
                    state,
                    TerminalState::Failed {
                        failure: TaskFailure::RunnerFailure { .. },
                        ..
                    }
                ));
            }
        }

        #[test]
        fn refuses_filtered_ignored_events_from_another_binary() {
            let executor = Replay::new(vec![
                Ok(result(
                    &matching_list_with_foreign_filtered_ignored(),
                    Completion::Succeeded,
                )),
                Ok(result(
                    &matching_run_with_foreign_filtered_ignored(),
                    Completion::Succeeded,
                )),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the observed foreign noise must become a task failure");

            assert!(matches!(
                state,
                TerminalState::Failed {
                    failure: TaskFailure::RunnerFailure { .. },
                    ..
                }
            ));
        }

        #[test]
        fn ignores_filtered_ignored_inventory_from_another_binary() {
            let executor = Replay::new(vec![
                Ok(result(
                    &matching_list_with_foreign_filtered_ignored(),
                    Completion::Succeeded,
                )),
                Ok(result(&matching_run(), Completion::Succeeded)),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("unselected foreign inventory must not affect an exact run");

            assert!(
                matches!(state, TerminalState::Passed { .. }),
                "unexpected state: {state:?}"
            );
        }

        #[test]
        fn requests_the_pinned_structured_result_boundary() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result(&matching_run(), Completion::Succeeded)),
            ]);

            verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the task must run");

            let requests = executor.requests.borrow();
            let run = requests.last().expect("the run request must exist");
            assert_eq!(run.stdout_capture, StdoutCapture::Structured);
            assert!(
                run.arguments
                    .windows(2)
                    .any(|pair| pair == ["--message-format", "libtest-json-plus"])
            );
            assert!(
                run.arguments
                    .windows(2)
                    .any(|pair| pair == ["--message-format-version", "0.1"])
            );
            assert!(run.environment.iter().any(|(name, value)| {
                name == EXPERIMENTAL_RESULT_ENVIRONMENT && value == EXPERIMENTAL_RESULT_ENABLED
            }));
        }

        #[test]
        fn fails_the_task_when_a_required_test_is_skipped() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result(&skipped_run(), Completion::Succeeded)),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the task must run");

            assert!(matches!(
                state,
                TerminalState::Failed {
                    failure: TaskFailure::SkippedRequiredTests {
                        count: NonZeroU32::MIN
                    },
                    ..
                }
            ));
        }

        #[test]
        fn fails_the_task_when_the_runner_result_is_unparseable() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result("not JSONL", Completion::Succeeded)),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the observed malformed result must become a task failure");

            assert!(matches!(
                state,
                TerminalState::Failed {
                    failure: TaskFailure::RunnerFailure { .. },
                    ..
                }
            ));
        }

        #[test]
        fn fails_the_task_when_successful_exit_disagrees_with_failed_results() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result(&failing_run(), Completion::Succeeded)),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the inconsistent observed result must become a task failure");

            assert!(matches!(
                state,
                TerminalState::Failed {
                    failure: TaskFailure::RunnerFailure { .. },
                    ..
                }
            ));
        }

        #[test]
        fn fails_the_task_when_the_runner_result_is_truncated() {
            let run = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::captured(
                    Capture::new("{}", 20_000_000).expect("the truncated capture must build"),
                    Capture::empty(),
                ),
            };
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(run),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the observed truncated result must become a task failure");

            assert!(matches!(
                state,
                TerminalState::Failed {
                    failure: TaskFailure::RunnerFailure { .. },
                    ..
                }
            ));
        }

        #[test]
        fn cancels_before_starting_the_list_child() {
            let cancellation = Cancellation::new();
            cancellation.request();
            let executor = Replay::new(Vec::new());

            let state = verified_run(&executor, &context(), &task(), &cancellation)
                .expect("cancellation must be a terminal state");

            assert!(matches!(
                state,
                TerminalState::Withheld {
                    reason: Withheld::Cancelled
                }
            ));
            assert!(executor.requests.borrow().is_empty());
        }

        #[test]
        fn cancels_after_listing_without_starting_the_run_child() {
            let cancellation = Cancellation::new();
            let executor = CancelsAfterChild {
                replay: Replay::new(vec![Ok(result(&matching_list(), Completion::Succeeded))]),
                cancellation: &cancellation,
            };

            let state = verified_run(&executor, &context(), &task(), &cancellation)
                .expect("cancellation must be a terminal state");

            assert!(matches!(
                state,
                TerminalState::Withheld {
                    reason: Withheld::Cancelled
                }
            ));
            assert_eq!(executor.replay.requests.borrow().len(), 1);
        }

        #[test]
        fn lists_before_running() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result(&matching_run(), Completion::Succeeded)),
            ]);

            verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the task must run");

            let issued: Vec<String> = executor
                .requests
                .borrow()
                .iter()
                .map(|request| request.arguments.join(" "))
                .collect();
            assert!(
                issued.first().is_some_and(|first| first.contains("list")),
                "the adapter must list first: {issued:?}"
            );
        }

        #[test]
        fn passes_the_default_filter_override_to_both_children() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result(&matching_run(), Completion::Succeeded)),
            ]);

            verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the task must run");

            assert!(
                executor.requests.borrow().iter().all(|request| request
                    .arguments
                    .iter()
                    .any(|argument| argument == "--ignore-default-filter")),
                "both children must ignore the default filter"
            );
        }

        #[test]
        fn selects_the_task_package_for_both_children() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result(&matching_run(), Completion::Succeeded)),
            ]);

            verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the task must run");

            assert!(
                executor.requests.borrow().iter().all(|request| request
                    .arguments
                    .windows(2)
                    .any(|pair| pair == ["--package", "alpha"])),
                "both children must compile the selected package"
            );
        }

        #[test]
        fn gives_every_child_the_owned_target_directory() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result(&matching_run(), Completion::Succeeded)),
            ]);

            verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the task must run");

            assert!(
                executor.requests.borrow().iter().all(|request| request
                    .environment
                    .iter()
                    .any(|(name, value)| name == "CARGO_TARGET_DIR" && value == "/owned/target")),
                "every child writes to the invocation-owned directory"
            );
            assert!(
                executor.requests.borrow().iter().all(|request| request
                    .arguments
                    .windows(2)
                    .any(|pair| pair == ["--target-dir", "/owned/target"])),
                "every child selects the invocation-owned target directory explicitly"
            );
            assert!(
                executor.requests.borrow().iter().all(|request| request
                    .environment
                    .iter()
                    .any(|(name, value)| name == "CARGO_RESOLVER_LOCKFILE_PATH"
                        && value == "/owned/Cargo.lock")),
                "every child shares the invocation-owned lockfile"
            );
        }

        #[test]
        fn fails_the_task_when_the_runner_reports_no_selected_test() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result(
                    "",
                    Completion::Failed {
                        exit: FailedExit::Code {
                            code: NonZeroU8::new(4).expect("four is non-zero"),
                        },
                    },
                )),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the task must run");

            assert!(
                matches!(
                    state,
                    TerminalState::Failed {
                        failure: TaskFailure::ZeroTestsSelected,
                        ..
                    }
                ),
                "unexpected state: {state:?}"
            );
        }

        #[test]
        fn fails_the_task_when_a_selected_test_fails() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Ok(result(
                    &failing_run(),
                    Completion::Failed {
                        exit: FailedExit::Code {
                            code: NonZeroU8::new(100).expect("one hundred is non-zero"),
                        },
                    },
                )),
            ]);

            let state = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect("the task must run");

            assert!(
                matches!(
                    state,
                    TerminalState::Failed {
                        failure: TaskFailure::ChildExit { .. },
                        ..
                    }
                ),
                "unexpected state: {state:?}"
            );
        }

        #[test]
        fn refuses_a_selection_that_does_not_round_trip() {
            let narrowed = r#"{"test-count":1,"rust-suites":{"alpha":{"package-name":"alpha",
            "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed",
            "testcases":{"tests::double::doubles_two":{"ignored":false,
            "filter-match":{"status":"matches"}}}}}}"#;
            let executor = Replay::new(vec![Ok(result(narrowed, Completion::Succeeded))]);

            let error = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect_err("a narrowed selection must refuse");

            assert!(
                error.to_string().contains("does not round-trip"),
                "unexpected rendering: {error}"
            );
            assert_eq!(
                error
                    .observation()
                    .and_then(Observation::command)
                    .map(ExternalCommand::program),
                Some("cargo")
            );
        }

        #[test]
        fn refuses_when_the_list_step_fails() {
            let executor = Replay::new(vec![Ok(result(
                "",
                Completion::Failed {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(101).expect("one hundred one is non-zero"),
                    },
                },
            ))]);

            let error = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect_err("a failing list must refuse");

            assert!(
                error.to_string().contains("could not list the selection"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn never_runs_tests_when_the_list_step_fails() {
            let executor = Replay::new(vec![Ok(result(
                "",
                Completion::Failed {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(101).expect("one hundred one is non-zero"),
                    },
                },
            ))]);

            verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect_err("a failing list must refuse");

            assert_eq!(
                executor.requests.borrow().len(),
                1,
                "no run may follow a failed list"
            );
        }

        #[test]
        fn refuses_a_foreign_task_scope() {
            let default = task();
            let unit = match default.scope() {
                TaskScope::TestUnit { unit } | TaskScope::TestUnitAndProperty { unit, .. } => {
                    Some(unit.clone())
                }
                TaskScope::CoverageUnit { .. }
                | TaskScope::CoverageProperty { .. }
                | TaskScope::MutationUnit { .. }
                | TaskScope::MutationProperty { .. } => None,
            }
            .expect("the fixture must be a test task");
            let foreign = Task::new(default.target().clone(), TaskScope::CoverageUnit { unit })
                .expect("the coverage task must build");

            let error = verified_run(
                &Replay::new(Vec::new()),
                &context(),
                &foreign,
                &Cancellation::new(),
            )
            .expect_err("a foreign scope must refuse");

            assert!(matches!(error, Error::ForeignScope { .. }));
        }

        #[test]
        fn retains_a_run_child_failure() {
            let executor = Replay::new(vec![
                Ok(result(&matching_list(), Completion::Succeeded)),
                Err(ProcessError::Spawn {
                    command: "cargo".to_owned(),
                    detail: "injected".to_owned(),
                }),
            ]);

            let error = verified_run(&executor, &context(), &task(), &Cancellation::new())
                .expect_err("a run child failure must propagate");

            assert!(matches!(error, Error::Child { .. }));
        }

        #[test]
        fn retains_a_selection_rendering_failure() {
            let mut refuse = |_tests: &[&TestId]| Err(selection::Error::EmptySelection);
            let executor = Replay::new(Vec::new());
            let mut execute = |request: &ChildRequest, cancellation: &Cancellation| {
                executor.cancel_execution(request, cancellation)
            };
            let error = verified_run_with(
                &context(),
                &task(),
                &Cancellation::new(),
                &mut refuse,
                &mut execute,
            )
            .expect_err("a rendering failure must propagate");

            assert!(matches!(error, Error::Selection { .. }));
        }

        #[test]
        fn withholds_an_admitted_list_cancelled_after_constructive_reap() {
            let executor =
                Replay::cancelling(vec![Ok(result(&matching_list(), Completion::Succeeded))], 0);
            let cancellation = Cancellation::new();
            let mut execute = |request: &ChildRequest, token: &Cancellation| {
                executor.cancel_execution(request, token)
            };

            let state = verified_run_with(
                &context(),
                &task(),
                &cancellation,
                &mut selection::render,
                &mut execute,
            )
            .expect("admitted list cancellation must remain a terminal state");

            assert!(matches!(
                state,
                TerminalState::Withheld {
                    reason: Withheld::Cancelled
                }
            ));
            assert_eq!(executor.requests.borrow().len(), 1);
            assert!(cancellation.requested());
        }

        #[test]
        fn withholds_an_admitted_run_cancelled_after_constructive_reap() {
            let executor = Replay::cancelling(
                vec![
                    Ok(result(&matching_list(), Completion::Succeeded)),
                    Ok(result("cancelled output", Completion::Succeeded)),
                ],
                1,
            );
            let cancellation = Cancellation::new();
            let mut execute = |request: &ChildRequest, token: &Cancellation| {
                executor.cancel_execution(request, token)
            };

            let state = verified_run_with(
                &context(),
                &task(),
                &cancellation,
                &mut selection::render,
                &mut execute,
            )
            .expect("admitted run cancellation must remain a terminal state");

            assert!(matches!(
                state,
                TerminalState::Withheld {
                    reason: Withheld::Cancelled
                }
            ));
            assert_eq!(executor.requests.borrow().len(), 2);
            assert!(cancellation.requested());
        }
    }
}

#[cfg(test)]
/// Nextest argument projection property tests, grouped by contract function.
mod proptests {
    use super::tests::{
        Replay, context, matching_list_with_filtered_ignored,
        matching_list_with_foreign_filtered_ignored, matching_run,
        matching_run_with_filtered_ignored, result, task,
        verified_run::scenario_matrix as unit_scenario_matrix,
    };
    use super::{run_arguments, verified_run};
    use crate::model::task::{TaskFailure, TerminalState};
    use crate::process::{Cancellation, Completion};
    use proptest::prelude::*;

    mod context {
        mod request {
            use super::super::super::run_arguments;
            use super::super::super::tests::context as fixture_context;
            use crate::contracts::selection::list_arguments;
            use crate::model::function::PackageName;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_each_exact_package_and_filter(
                    package in "[a-z]{1,12}", name in "[a-z]{1,20}", list in any::<bool>(),
                ) {
                    let mut context = fixture_context();
                    context.package = PackageName::parse(&package).map_err(|source| TestCaseError::fail(source.to_string()))?;
                    let filter = format!("test(={name})");
                    let arguments = if list { Vec::from(list_arguments(&filter)) } else { run_arguments(&filter) };
                    let request = context.request(arguments);
                    prop_assert!(!request.arguments.iter().any(|value| value == "--workspace"));
                    prop_assert!(request.arguments.windows(2).any(|values| values == ["--package", package.as_str()]));
                    prop_assert!(request.arguments.windows(2).any(|values| values == ["-E", filter.as_str()]));
                    prop_assert_eq!(request.arguments.iter().filter(|value| *value == "--package").count(), 1);
                }
            }
        }
    }

    mod run_arguments {
        use super::*;

        proptest! {
            #[test]
            fn preserves_every_generated_filterset(filterset in ".{0,128}") {
                let arguments = run_arguments(&filterset);

                prop_assert_eq!(arguments.last(), Some(&filterset));
                prop_assert_eq!(
                    arguments.iter().filter(|argument| *argument == "--workspace").count(),
                    1
                );
            }
        }
    }

    mod verified_run {
        use super::*;
        use core::ops::Range;
        use proptest::test_runner::Config;

        const PROVENANCE_CASES: Range<u8> = u8::MIN..5;

        proptest! {
            #![proptest_config(Config::with_cases(2))]

            #[test]
            fn preserves_every_exact_scenario_in_generated_order(reverse in any::<bool>()) {
                prop_assert_eq!(unit_scenario_matrix(reverse), 28);
            }
        }

        proptest! {
            #[test]
            fn admits_only_inventory_proven_filtered_ignored_noise(
                provenance in PROVENANCE_CASES,
            ) {
                let mut list = matching_list_with_filtered_ignored();
                let mut run = matching_run_with_filtered_ignored();
                match provenance {
                    0 => {}
                    1 => {
                        list = list.replace(
                            r#""tests::isolated::child":{"ignored":true"#,
                            r#""tests::isolated::child":{"ignored":false"#,
                        );
                    }
                    2 => {
                        list = list.replace(
                            r#""reason":"ignored""#,
                            r#""reason":"expression""#,
                        );
                    }
                    3 => {
                        list = list.replace(
                            r#""reason":"ignored""#,
                            r#""reason":"default-filter""#,
                        );
                    }
                    _ => {
                        list = matching_list_with_foreign_filtered_ignored();
                        run = matching_run();
                    }
                }
                let executor = Replay::new(vec![
                    Ok(result(&list, Completion::Succeeded)),
                    Ok(result(&run, Completion::Succeeded)),
                ]);

                let state = verified_run(
                    &executor,
                    &context(),
                    &task(),
                    &Cancellation::new(),
                )?;

                if provenance == 0 || provenance == 4 {
                    let passed = matches!(state, TerminalState::Passed { .. });
                    prop_assert!(passed);
                } else {
                    let refused = matches!(
                        state,
                        TerminalState::Failed {
                            failure: TaskFailure::RunnerFailure { .. },
                            ..
                        }
                    );
                    prop_assert!(refused);
                }
            }
        }
    }
}
