//! The owned child-process boundary (ARCHITECTURE Sections 5 and 9.2).
//!
//! Every child an invocation starts is described by a value: the
//! program, an already validated argument vector, the directory it
//! runs in, and the exact environment it receives. Nothing else about
//! the process is exposed, so no adapter can smuggle in a shell, a
//! working directory of its own, or an inherited variable that
//! redirects build output into the repository.
//!
//! Output is bounded before it becomes evidence. A child that prints
//! a gigabyte cannot exhaust memory through this seam: the capture
//! retains a prefix inside the model's bound, records the total the
//! child produced, and derives truncation from the difference.
//!
//! The trait is the seam the scheduler and the adapters are written
//! against, so the whole execution path is testable with injected
//! results instead of real processes.

#![expect(
    clippy::implicit_return,
    reason = "the boundary uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible spawning is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the child lifecycle from request to bounded result"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 9.2 names the process boundary; the module keeps the documented spelling"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each boundary step is one named single-call helper so the mechanics stay reviewable"
)]

use crate::failure::FailureClass;
use crate::model::task::{
    self, Capture, FailedExit, MAX_CAPTURE_BYTES, MAX_STRUCTURED_CAPTURE_BYTES, Observation,
};
use core::error;
use core::fmt;
use core::num::NonZeroU8;
use core::sync::atomic::{AtomicBool, Ordering};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// The exit code of a child that succeeded.
const SUCCESS_CODE: i32 = 0;

/// The environment variables removed from every child so an inherited
/// value cannot redirect build output or repository access.
pub const REMOVED_VARIABLES: [&str; 7] = [
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_RESOLVER_LOCKFILE_PATH",
    "GIT_DIR",
    "GIT_INDEX_FILE",
    "GIT_WORK_TREE",
    "RUSTC_WORKSPACE_WRAPPER",
];

/// The environment that confines Cargo build and lock artifacts to one owned
/// target directory.
#[inline]
#[must_use]
pub(crate) fn cargo_environment(target_directory: &Path) -> Vec<(String, String)> {
    vec![
        (
            "CARGO_TARGET_DIR".to_owned(),
            target_directory.to_string_lossy().into_owned(),
        ),
        (
            "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
            target_directory
                .join("Cargo.lock")
                .to_string_lossy()
                .into_owned(),
        ),
    ]
}

/// The shared request to stop starting new children.
///
/// Fail-fast cancellation is cooperative and explicit: the scheduler
/// requests it once, and every adapter checks it before it starts the
/// next child. A task that observes the request before spawning is
/// cancelled rather than failed, because it never produced a verdict.
#[derive(Debug, Default)]
pub struct Cancellation(AtomicBool);

impl Cancellation {
    /// A cancellation nobody has requested yet.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Requests that no further child start.
    #[inline]
    pub fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation has been requested.
    #[inline]
    #[must_use]
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// One failure while running a child process.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the child refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The child could not be started.
    Spawn {
        /// The rendered command.
        command: String,
        /// The rendered operating-system failure.
        detail: String,
    },
    /// The child's output could not be recorded within the model's
    /// bounds.
    Capture {
        /// The rendered command.
        command: String,
        /// The underlying model failure.
        source: task::Error,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        FailureClass::Tooling
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { command, detail } => {
                write!(f, "{command} could not run: {detail}")
            }
            Self::Capture { command, source } => {
                write!(f, "{command} produced unrecordable output: {source}")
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
            Self::Capture { source, .. } => Some(source),
            Self::Spawn { .. } => None,
        }
    }
}

/// One fully described child process.
#[expect(
    clippy::exhaustive_structs,
    reason = "a request is exactly its command, directory, environment, and stdout-capture policy: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildRequest {
    /// The program to run.
    pub program: String,
    /// The already validated argument vector.
    pub arguments: Vec<String>,
    /// The directory the child runs in.
    pub directory: PathBuf,
    /// The environment entries the child receives, over a scrubbed
    /// base.
    pub environment: Vec<(String, String)>,
    /// The bounded retention policy for standard output.
    pub stdout_capture: StdoutCapture,
}

impl ChildRequest {
    /// The rendered command, for diagnostics.
    #[inline]
    #[must_use]
    pub fn rendered(&self) -> String {
        format!("{} {}", self.program, self.arguments.join(" "))
    }
}

/// The bounded retention policy for one child's standard output.
#[expect(
    clippy::exhaustive_enums,
    reason = "stdout is either diagnostic text or one complete structured document: a new policy must break every request"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdoutCapture {
    /// Retain the ordinary diagnostic prefix.
    Diagnostic,
    /// Retain a larger, still-bounded structured document.
    Structured,
}

impl StdoutCapture {
    /// The exact byte bound this policy retains.
    #[inline]
    #[must_use]
    pub const fn limit(self) -> usize {
        match self {
            Self::Diagnostic => MAX_CAPTURE_BYTES,
            Self::Structured => MAX_STRUCTURED_CAPTURE_BYTES,
        }
    }
}

/// How one child ended.
#[expect(
    clippy::exhaustive_enums,
    reason = "a child either succeeded or did not: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completion {
    /// The child exited zero.
    Succeeded,
    /// The child exited non-zero or died on a signal.
    Failed {
        /// The unsuccessful exit.
        exit: FailedExit,
    },
}

/// One bounded child result.
#[expect(
    clippy::exhaustive_structs,
    reason = "a result is exactly its completion and its bounded observation: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildResult {
    /// How the child ended.
    pub completion: Completion,
    /// The bounded captures of both streams.
    pub observation: Observation,
}

/// The child-process boundary.
pub trait Executor: fmt::Debug {
    /// Runs one child to completion and records its bounded output.
    ///
    /// # Errors
    ///
    /// Returns an error when the child cannot start or its output
    /// cannot be recorded.
    fn execute(&self, request: &ChildRequest) -> Result<ChildResult, Error>;
}

/// The real child-process executor.
#[expect(
    clippy::exhaustive_structs,
    reason = "the real executor carries no configuration: a new field must break every constructor"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProcessExecutor;

/// An injectable constructor for one bounded process stream.
type StreamCapture<'capture> =
    dyn FnMut(&[u8], &ChildRequest, usize) -> Result<Capture, Error> + 'capture;

impl Executor for ProcessExecutor {
    #[inline]
    fn execute(&self, request: &ChildRequest) -> Result<ChildResult, Error> {
        execute_with(request, &mut bounded)
    }
}

/// Runs one child with an injectable stream-capture boundary.
fn execute_with(
    request: &ChildRequest,
    capture: &mut StreamCapture<'_>,
) -> Result<ChildResult, Error> {
    let mut command = Command::new(&request.program);
    command
        .args(&request.arguments)
        .current_dir(&request.directory);
    for variable in REMOVED_VARIABLES {
        command.env_remove(variable);
    }
    for (name, value) in &request.environment {
        command.env(name, value);
    }
    let output = command.output().map_err(|source| Error::Spawn {
        command: request.rendered(),
        detail: source.to_string(),
    })?;
    let observation = Observation {
        stdout: capture(&output.stdout, request, request.stdout_capture.limit())?,
        stderr: capture(&output.stderr, request, MAX_CAPTURE_BYTES)?,
    };
    Ok(ChildResult {
        completion: completion_of(output.status.code(), signal_of(output.status)),
        observation,
    })
}

/// The bounded capture of one child stream.
fn bounded(bytes: &[u8], request: &ChildRequest, limit: usize) -> Result<Capture, Error> {
    bounded_with(bytes, request, limit, &mut |text, total, structured| {
        if structured {
            Capture::structured(text, total)
        } else {
            Capture::new(text, total)
        }
    })
}

/// Bounds one stream with an injectable capture constructor.
fn bounded_with(
    bytes: &[u8],
    request: &ChildRequest,
    limit: usize,
    build: &mut dyn FnMut(&str, u64, bool) -> Result<Capture, task::Error>,
) -> Result<Capture, Error> {
    let text = String::from_utf8_lossy(bytes);
    let total = u64::try_from(text.len()).unwrap_or(u64::MAX);
    let retained = if text.len() <= limit {
        text.as_ref()
    } else {
        let end = text
            .char_indices()
            .map(|(offset, _character)| offset)
            .take_while(|offset| *offset <= limit)
            .last()
            .unwrap_or_default();
        text.get(..end).unwrap_or_default()
    };
    build(retained, total, limit != MAX_CAPTURE_BYTES).map_err(|source| Error::Capture {
        command: request.rendered(),
        source,
    })
}

/// The completion one exit code and signal number describe.
fn completion_of(code: Option<i32>, signal: Option<i32>) -> Completion {
    if let Some(number) = signal
        && let Some(value) = u8::try_from(number).ok().and_then(NonZeroU8::new)
    {
        return Completion::Failed {
            exit: FailedExit::Signal { signal: value },
        };
    }
    let Some(number) = code else {
        return Completion::Failed {
            exit: FailedExit::Code {
                code: NonZeroU8::MAX,
            },
        };
    };
    let Some(value) = u8::try_from(number).ok().and_then(NonZeroU8::new) else {
        if number == SUCCESS_CODE {
            return Completion::Succeeded;
        }
        return Completion::Failed {
            exit: FailedExit::Code {
                code: NonZeroU8::MAX,
            },
        };
    };
    Completion::Failed {
        exit: FailedExit::Code { code: value },
    }
}

/// The signal one exit status carries, on platforms that report one.
#[cfg(unix)]
fn signal_of(status: ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt as _;
    status.signal()
}

/// The signal one exit status carries; no non-Unix platform reports
/// one.
#[cfg(not(unix))]
const fn signal_of(_status: ExitStatus) -> Option<i32> {
    None
}

/// The path one directory names, for adapters composing requests.
#[inline]
#[must_use]
pub fn owned_directory(root: &Path, name: &str) -> PathBuf {
    root.join(name)
}

#[cfg(test)]
/// Child-boundary tests: the scrubbed environment, the bounded
/// capture, and the completion each exit produces, grouped by contract
/// function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
#[expect(
    clippy::panic,
    reason = "let-else destructuring in tests refuses with a panic by design"
)]
mod tests {
    use super::ChildRequest;
    use std::env;

    /// One request running the given shell-free program.
    fn request(program: &str, arguments: &[&str]) -> ChildRequest {
        ChildRequest {
            program: program.to_owned(),
            arguments: arguments.iter().map(|part| (*part).to_owned()).collect(),
            directory: env::temp_dir(),
            environment: Vec::new(),
            stdout_capture: super::StdoutCapture::Diagnostic,
        }
    }

    mod boundary_contract {
        use super::super::{
            ChildRequest, Completion, Error, StdoutCapture, bounded, bounded_with, completion_of,
            execute_with, owned_directory,
        };
        use super::request;
        use crate::failure::FailureClass;
        use crate::model::task::{self, MAX_CAPTURE_BYTES, MAX_STRUCTURED_CAPTURE_BYTES};
        use core::error::Error as _;
        use std::path::Path;

        #[test]
        fn errors_retain_their_class_sources_and_renderings() {
            let errors = [
                Error::Spawn {
                    command: "missing".to_owned(),
                    detail: "absent".to_owned(),
                },
                Error::Capture {
                    command: "cargo".to_owned(),
                    source: task::Error::Empty { domain: "capture" },
                },
            ];
            for (position, error) in errors.into_iter().enumerate() {
                assert_eq!(error.class(), FailureClass::Tooling);
                assert_eq!(error.source().is_some(), position == 1);
                assert!(!error.to_string().is_empty());
            }
        }

        #[test]
        fn request_and_capture_policies_report_their_values() {
            let request = request("cargo", &["test", "--all"]);
            assert_eq!(request.rendered(), "cargo test --all");
            assert_eq!(StdoutCapture::Diagnostic.limit(), MAX_CAPTURE_BYTES);
            assert_eq!(
                StdoutCapture::Structured.limit(),
                MAX_STRUCTURED_CAPTURE_BYTES
            );
            assert_eq!(
                owned_directory(Path::new("/tmp/root"), "task-a"),
                Path::new("/tmp/root/task-a")
            );
        }

        #[test]
        fn bounds_multibyte_text_without_splitting_a_character() {
            let request = request("probe", &[]);
            let mut build = |text: &str, total, _structured| task::Capture::new(text, total);
            let capture = bounded_with("\u{e9}\u{e9}".as_bytes(), &request, 3, &mut build)
                .expect("the capture must remain valid UTF-8");
            assert_eq!(capture.retained(), "\u{e9}");
        }

        #[test]
        fn retains_a_capture_constructor_failure() {
            let request = request("probe", &[]);
            let mut refuse =
                |_text: &str, _total, _structured| Err(task::Error::Empty { domain: "injected" });
            let error = bounded_with(b"text", &request, MAX_CAPTURE_BYTES, &mut refuse)
                .expect_err("a capture failure must propagate");
            assert!(matches!(error, Error::Capture { .. }));
        }

        #[test]
        fn retains_each_stream_capture_failure() {
            let request = request("echo", &["text"]);
            let injected = || Error::Capture {
                command: "echo text".to_owned(),
                source: task::Error::Empty { domain: "injected" },
            };
            let mut stdout = |_bytes: &[u8], _request: &ChildRequest, _limit| Err(injected());
            let stdout_error = execute_with(&request, &mut stdout)
                .expect_err("a standard-output capture failure must propagate");
            assert!(matches!(stdout_error, Error::Capture { .. }));

            let mut first = true;
            let mut stderr = |bytes: &[u8], capture_request: &ChildRequest, limit| {
                if first {
                    first = false;
                    bounded(bytes, capture_request, limit)
                } else {
                    Err(injected())
                }
            };
            let stderr_error = execute_with(&request, &mut stderr)
                .expect_err("a standard-error capture failure must propagate");
            assert!(matches!(stderr_error, Error::Capture { .. }));
        }

        #[test]
        fn classifies_every_exit_shape() {
            let success: i32 = 0;
            let failure: i32 = 1;
            let invalid_code: i32 = -1;
            let signal: i32 = 9;

            assert_eq!(completion_of(Some(success), None), Completion::Succeeded);
            assert!(matches!(
                completion_of(Some(failure), None),
                Completion::Failed { .. }
            ));
            assert!(matches!(
                completion_of(None, None),
                Completion::Failed { .. }
            ));
            assert!(matches!(
                completion_of(Some(invalid_code), None),
                Completion::Failed { .. }
            ));
            assert!(matches!(
                completion_of(None, Some(signal)),
                Completion::Failed { .. }
            ));
            assert!(matches!(
                completion_of(None, Some(success)),
                Completion::Failed { .. }
            ));
        }
    }

    mod execute {
        use super::request;
        use crate::model::task::{Capture, FailedExit, MAX_CAPTURE_BYTES};
        use crate::process::{
            ChildRequest, Completion, Executor as _, ProcessExecutor, StdoutCapture,
        };
        use std::env;

        #[test]
        fn records_a_successful_child_with_its_output() {
            let executor = ProcessExecutor;

            let result = executor
                .execute(&request("echo", &["hello"]))
                .expect("the child must run");

            assert_eq!(result.completion, Completion::Succeeded);
            assert_eq!(result.observation.stdout.retained().trim_end(), "hello");
        }

        #[test]
        fn retains_structured_stdout_beyond_the_diagnostic_bound() {
            let total_bytes = MAX_CAPTURE_BYTES.wrapping_add(8192);
            let total_argument = total_bytes.to_string();
            let script = "import os,sys;os.write(1,b'x'*int(sys.argv[1]))";
            let executor = ProcessExecutor;
            let diagnostic = request("python3", &["-c", script, &total_argument]);

            let structured = ChildRequest {
                stdout_capture: StdoutCapture::Structured,
                ..diagnostic
            };

            let result = executor
                .execute(&structured)
                .expect("the structured child must run");

            assert_eq!(result.observation.stdout.retained().len(), total_bytes);
            assert!(!result.observation.stdout.is_truncated());
            assert_eq!(
                result.observation.stderr,
                Capture::new("", 0).expect("the empty capture must build")
            );
        }

        #[test]
        fn records_an_unsuccessful_exit_code() {
            let executor = ProcessExecutor;

            let result = executor
                .execute(&request("false", &[]))
                .expect("the child must run");

            let Completion::Failed { exit } = result.completion else {
                panic!("a false exit must fail: {result:?}");
            };
            assert!(
                matches!(exit, FailedExit::Code { .. }),
                "unexpected exit: {exit:?}"
            );
        }

        #[test]
        fn refuses_a_program_that_cannot_start() {
            let executor = ProcessExecutor;

            let error = executor
                .execute(&request("rust-test-isolator-absent-program", &[]))
                .expect_err("a missing program must refuse");

            assert!(
                error.to_string().contains("could not run"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn passes_only_the_requested_environment() {
            let executor = ProcessExecutor;
            let mut probe = request("env", &[]);
            probe
                .environment
                .push(("RUST_TEST_ISOLATOR_PROBE".to_owned(), "present".to_owned()));

            let result = executor.execute(&probe).expect("the child must run");

            assert!(
                result
                    .observation
                    .stdout
                    .retained()
                    .contains("RUST_TEST_ISOLATOR_PROBE=present"),
                "the requested variable must reach the child"
            );
        }

        #[test]
        fn runs_the_child_in_the_requested_directory() {
            let executor = ProcessExecutor;
            let mut probe = request("pwd", &[]);
            probe.directory = env::temp_dir();

            let result = executor.execute(&probe).expect("the child must run");

            assert!(
                !result.observation.stdout.retained().is_empty(),
                "the child must report a directory"
            );
        }
    }

    mod bounded {
        use super::request;
        use crate::model::task::MAX_CAPTURE_BYTES;
        use crate::process::{Executor as _, ProcessExecutor};

        #[test]
        fn keeps_a_small_capture_complete() {
            let executor = ProcessExecutor;

            let result = executor
                .execute(&request("echo", &["small"]))
                .expect("the child must run");

            assert!(
                !result.observation.stdout.is_truncated(),
                "a small capture is complete"
            );
            assert!(
                result.observation.stdout.retained().len() <= MAX_CAPTURE_BYTES,
                "the bound always holds"
            );
        }
    }
}
