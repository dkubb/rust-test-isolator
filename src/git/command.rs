//! The argument-vector Git runner seam (ARCHITECTURE Section 6.1).
//!
//! The seam exists so the pure resolution mechanics can be exercised
//! without a subprocess and so no selector text can ever reach a
//! shell: a call is a slice of already validated arguments, and the
//! runner hands that slice to the operating system unchanged.
//!
//! A completed call is one of three outcomes rather than a status
//! integer a caller might forget to check. Success carries the
//! captured output; a non-zero exit carries its code, because
//! ARCHITECTURE Section 6.2 requires `merge-base --is-ancestor` to
//! distinguish exit one (not an ancestor, a refusal) from any greater
//! exit (an operational error); and a call killed by a signal carries
//! no code at all, so it can never be mistaken for a refusal.
//!
//! The process runner neutralizes inherited repository overrides and
//! global and system configuration. Removing `GIT_DIR`,
//! `GIT_WORK_TREE`, and `GIT_INDEX_FILE` keeps an inherited value from
//! redirecting the tool at another repository or corrupting the real
//! index. Neutralizing global and system configuration keeps the
//! recorded inputs a property of the repository rather than of the
//! developer's machine: a per-developer global ignore rule must not
//! decide whether a file on disk is executed source. The repository's
//! own configuration and its committed ignore rules still apply.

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
    reason = "items follow the call lifecycle from outcome to runner to helper"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
use crate::failure::FailureClass;
use crate::process::{Cancellation, CancellationSnapshot, ChildExecution};
use core::error;
use core::fmt;
use core::num::NonZeroI32;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The environment overrides removed from every spawned `git` so an
/// inherited value can never redirect the adapter at another
/// repository or at the repository's real index.
pub const REMOVED_VARIABLES: [&str; 3] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"];

/// The path handed to `GIT_CONFIG_GLOBAL` to neutralize the
/// developer's global configuration.
pub const NEUTRAL_CONFIG: &str = "/dev/null";

/// One failure while running a Git command.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the runner refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The command could not be started.
    Spawn {
        /// The argument vector that could not run.
        arguments: Vec<String>,
        /// The rendered operating-system failure.
        detail: String,
    },
    /// A command that had to succeed did not.
    Failed {
        /// The argument vector that failed.
        arguments: Vec<String>,
        /// The rendered completion.
        completion: String,
    },
    /// A command produced output outside UTF-8, which no Git value
    /// this adapter reads is allowed to be.
    Encoding {
        /// The argument vector whose output could not be decoded.
        arguments: Vec<String>,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    ///
    /// Every runner failure is an external-tool failure: the adapter
    /// asked Git a question and did not receive an answer it can use.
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
            Self::Spawn { arguments, detail } => {
                write!(f, "git {} could not run: {detail}", rendered(arguments))
            }
            Self::Failed {
                arguments,
                completion,
            } => write!(f, "git {} {completion}", rendered(arguments)),
            Self::Encoding { arguments } => write!(
                f,
                "git {} produced output outside UTF-8",
                rendered(arguments)
            ),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// The rendered argument vector used in diagnostics.
fn rendered(arguments: &[String]) -> String {
    arguments.join(" ")
}

/// One completed Git call.
///
/// The three outcomes are distinct because ARCHITECTURE Section 6.2
/// gives them distinct meanings: a refusal carries the exit code the
/// ancestry probe reads, and a signalled call carries none, so it can
/// never be read as a refusal.
#[expect(
    clippy::exhaustive_enums,
    reason = "a completed call succeeded, exited non-zero, or was signalled: a fourth case must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion {
    /// The call exited zero; the captured standard output follows
    /// exactly as Git wrote it, because a blob's trailing newline is
    /// part of the source the parser and the line table read.
    Succeeded {
        /// The verbatim standard output.
        stdout: String,
    },
    /// The call exited non-zero.
    Refused {
        /// The exit code, which is never zero.
        code: NonZeroI32,
        /// The captured standard error, with trailing newlines
        /// removed.
        stderr: String,
    },
    /// The call was terminated by a signal, so it carries no exit
    /// code. This is always an operational failure.
    Signalled,
}

impl fmt::Display for Completion {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Succeeded { .. } => f.write_str("succeeded"),
            Self::Refused { code, stderr } => write!(f, "exited {code}: {stderr}"),
            Self::Signalled => f.write_str("was terminated by a signal"),
        }
    }
}

/// One affine result from the cancellable Git dispatch boundary.
///
/// Construction and exact cancellation evidence stay private. Public callers
/// can distinguish completion from cancellation and borrow the completed Git
/// outcome without gaining authority to fabricate cancellation evidence.
///
/// The carrier is affine and cannot be duplicated:
///
/// ```compile_fail
/// use rust_test_isolator::git::command::CancellableGitExecution;
///
/// fn duplicate(execution: CancellableGitExecution) {
///     let _duplicate = execution.clone();
/// }
/// ```
///
/// Its private representation cannot be destructured by callers:
///
/// ```compile_fail
/// use rust_test_isolator::git::command::CancellableGitExecution;
///
/// fn unwrap(execution: CancellableGitExecution) {
///     let CancellableGitExecution(_private) = execution;
/// }
/// ```
#[derive(Debug)]
pub struct CancellableGitExecution(ChildExecution<Completion, GitCancellation>);

impl CancellableGitExecution {
    /// Whether cancellation prevented this exact Git dispatch.
    #[inline]
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self.0, ChildExecution::Cancelled(_))
    }

    /// The completed Git outcome, absent only when cancellation won.
    #[inline]
    #[must_use]
    pub const fn completed(&self) -> Option<&Completion> {
        match &self.0 {
            ChildExecution::Completed(completion) => Some(completion),
            ChildExecution::Cancelled(_cancelled) => None,
        }
    }
}

/// The exact Git invocation whose admission cancellation closed.
#[derive(Debug, PartialEq, Eq)]
enum GitInvocation {
    /// One call using the repository's ordinary index.
    Repository {
        /// The exact argument vector.
        arguments: Vec<String>,
    },
    /// One call using the invocation-owned index.
    Indexed {
        /// The exact invocation-owned index path.
        index_file: PathBuf,
        /// The exact argument vector.
        arguments: Vec<String>,
    },
}

/// Exact private evidence for one Git dispatch refused before start.
#[derive(Debug, PartialEq, Eq)]
struct GitCancellation {
    /// The exact dispatch inputs.
    invocation: GitInvocation,
    /// The one atomic cause observation that closed admission.
    snapshot: CancellationSnapshot,
}

/// The Git process boundary.
///
/// Implementations receive already validated argument vectors and
/// return one completed call. Nothing else about the process is
/// exposed, so no caller can add a shell, a working directory, or an
/// environment variable of its own.
pub trait Runner: fmt::Debug {
    /// Runs one argument vector in the repository.
    ///
    /// # Errors
    ///
    /// Returns an error when the command cannot start or its output
    /// lies outside UTF-8.
    fn run(&self, arguments: &[&str]) -> Result<Completion, Error>;

    /// Dispatches one argument vector unless cancellation already closed
    /// admission at this boundary.
    ///
    /// The default takes one atomic cancellation snapshot. An open snapshot
    /// delegates once to [`Self::run`]; a requested or poisoned snapshot
    /// returns exact before-start evidence without calling the runner.
    /// Process-owning interruption of an admitted Git child is a stronger
    /// implementation responsibility and is not claimed by this default.
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Self::run`].
    #[inline]
    fn run_cancellable(
        &self,
        arguments: &[&str],
        cancellation: &Cancellation,
    ) -> Result<CancellableGitExecution, Error> {
        let snapshot = cancellation.snapshot();
        if snapshot != CancellationSnapshot::Open {
            return Ok(CancellableGitExecution(ChildExecution::Cancelled(
                GitCancellation {
                    invocation: GitInvocation::Repository {
                        arguments: owned(arguments),
                    },
                    snapshot,
                },
            )));
        }
        self.run(arguments)
            .map(ChildExecution::Completed)
            .map(CancellableGitExecution)
    }

    /// Runs one argument vector against an invocation-owned index file
    /// instead of the repository's real index.
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Runner::run`].
    fn run_with_index(&self, index_file: &Path, arguments: &[&str]) -> Result<Completion, Error>;

    /// Dispatches one indexed argument vector unless cancellation already
    /// closed admission at this boundary.
    ///
    /// The default has the same single-snapshot and natural-completion
    /// semantics as [`Self::run_cancellable`].
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Self::run_with_index`].
    #[inline]
    fn run_with_index_cancellable(
        &self,
        index_file: &Path,
        arguments: &[&str],
        cancellation: &Cancellation,
    ) -> Result<CancellableGitExecution, Error> {
        let snapshot = cancellation.snapshot();
        if snapshot != CancellationSnapshot::Open {
            return Ok(CancellableGitExecution(ChildExecution::Cancelled(
                GitCancellation {
                    invocation: GitInvocation::Indexed {
                        index_file: index_file.to_path_buf(),
                        arguments: owned(arguments),
                    },
                    snapshot,
                },
            )));
        }
        self.run_with_index(index_file, arguments)
            .map(ChildExecution::Completed)
            .map(CancellableGitExecution)
    }
}

/// The real Git process runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRunner {
    /// A directory inside the repository every call runs from.
    directory: PathBuf,
}

impl ProcessRunner {
    /// Builds a runner that issues every call from `directory`.
    #[inline]
    #[must_use]
    pub const fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    /// The directory every call runs from.
    #[inline]
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Builds the deterministic `git` invocation every call uses.
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new("git");
        command.arg("-C").arg(&self.directory).args(arguments);
        for variable in REMOVED_VARIABLES {
            command.env_remove(variable);
        }
        command
            .env("GIT_CONFIG_GLOBAL", NEUTRAL_CONFIG)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
    }

    /// Runs one prepared command and classifies its completion.
    fn capture(command: &mut Command, arguments: &[&str]) -> Result<Completion, Error> {
        let output = command.output().map_err(|source| Error::Spawn {
            arguments: owned(arguments),
            detail: source.to_string(),
        })?;
        Self::classify(output, arguments)
    }

    /// Classifies one already captured process output.
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the classifier is a process-result seam exercised without signalling this test process"
        )
    )]
    fn classify(output: Output, arguments: &[&str]) -> Result<Completion, Error> {
        let Some(code) = output.status.code() else {
            return Ok(Completion::Signalled);
        };
        let Some(refused) = NonZeroI32::new(code) else {
            let stdout = String::from_utf8(output.stdout).map_err(|_error| Error::Encoding {
                arguments: owned(arguments),
            })?;
            return Ok(Completion::Succeeded { stdout });
        };
        Ok(Completion::Refused {
            code: refused,
            stderr: trimmed(&String::from_utf8_lossy(&output.stderr)),
        })
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "this owner retains the default; admitted-child interruption belongs to the direct child"
)]
impl Runner for ProcessRunner {
    #[inline]
    fn run(&self, arguments: &[&str]) -> Result<Completion, Error> {
        Self::capture(&mut self.command(arguments), arguments)
    }

    #[inline]
    fn run_with_index(&self, index_file: &Path, arguments: &[&str]) -> Result<Completion, Error> {
        let mut command = self.command(arguments);
        command.env("GIT_INDEX_FILE", index_file);
        Self::capture(&mut command, arguments)
    }
}

/// The owned rendering of one argument vector.
fn owned(arguments: &[&str]) -> Vec<String> {
    arguments
        .iter()
        .map(|argument| (*argument).to_owned())
        .collect()
}

/// One text with its trailing newlines removed.
fn trimmed(text: &str) -> String {
    text.trim_end_matches(['\n', '\r']).to_owned()
}

/// Runs one call that must succeed and returns its output.
///
/// # Errors
///
/// Returns an error when the call cannot start, does not exit zero, or
/// produces output outside UTF-8.
#[inline]
pub fn output<Argument>(runner: &dyn Runner, vector: &[Argument]) -> Result<String, Error>
where
    Argument: AsRef<str>,
{
    let arguments: Vec<&str> = vector.iter().map(AsRef::as_ref).collect();
    match runner.run(&arguments)? {
        Completion::Succeeded { stdout } => Ok(trimmed(&stdout)),
        completion @ (Completion::Refused { .. } | Completion::Signalled) => Err(Error::Failed {
            arguments: owned(&arguments),
            completion: completion.to_string(),
        }),
    }
}

/// Runs one call whose non-zero exit is a meaningful answer rather
/// than a failure: `Some` output on success and `None` on any
/// non-zero exit.
///
/// A signalled call is not an answer and stays a failure.
///
/// # Errors
///
/// Returns an error when the call cannot start, is signalled, or
/// produces output outside UTF-8.
#[inline]
pub fn probe<Argument>(runner: &dyn Runner, vector: &[Argument]) -> Result<Option<String>, Error>
where
    Argument: AsRef<str>,
{
    let arguments: Vec<&str> = vector.iter().map(AsRef::as_ref).collect();
    match runner.run(&arguments)? {
        Completion::Succeeded { stdout } => Ok(Some(trimmed(&stdout))),
        Completion::Refused { .. } => Ok(None),
        Completion::Signalled => Err(Error::Failed {
            arguments: owned(&arguments),
            completion: Completion::Signalled.to_string(),
        }),
    }
}

/// Runs one call whose output must not be trimmed, such as a blob's
/// bytes: `Some` verbatim output on success and `None` on any non-zero
/// exit.
///
/// # Errors
///
/// Returns an error when the call cannot start, is signalled, or
/// produces output outside UTF-8.
#[inline]
pub fn verbatim<Argument>(runner: &dyn Runner, vector: &[Argument]) -> Result<Option<String>, Error>
where
    Argument: AsRef<str>,
{
    let arguments: Vec<&str> = vector.iter().map(AsRef::as_ref).collect();
    match runner.run(&arguments)? {
        Completion::Succeeded { stdout } => Ok(Some(stdout)),
        Completion::Refused { .. } => Ok(None),
        Completion::Signalled => Err(Error::Failed {
            arguments: owned(&arguments),
            completion: Completion::Signalled.to_string(),
        }),
    }
}

#[cfg(test)]
/// Runner tests: the three completion outcomes, environment hygiene,
/// and the two helper contracts, grouped by contract function.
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
    clippy::missing_trait_methods,
    reason = "injected runners intentionally exercise the cancellable defaults"
)]
mod tests {
    use super::{Completion, Error, ProcessRunner, Runner};
    use core::cell::RefCell;
    use fixture_harness::scenario::Linear;
    use fixture_harness::scratch::Repo;
    use std::path::{Path, PathBuf};

    /// A runner that repeats one prepared answer.
    #[derive(Debug)]
    struct FixedRunner(Result<Completion, Error>);

    impl Runner for FixedRunner {
        fn run(&self, _arguments: &[&str]) -> Result<Completion, Error> {
            self.0.clone()
        }

        fn run_with_index(
            &self,
            _index_file: &Path,
            _arguments: &[&str],
        ) -> Result<Completion, Error> {
            self.0.clone()
        }
    }

    /// One exact call observed by an injected runner.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        /// One ordinary repository call.
        Repository(Vec<String>),
        /// One invocation-owned-index call.
        Indexed(PathBuf, Vec<String>),
    }

    /// An injected ordinary runner with a complete call ledger.
    #[derive(Debug)]
    struct Replay {
        /// The exact result every call returns.
        result: Result<Completion, Error>,
        /// Every ordinary call the cancellable default delegated.
        calls: RefCell<Vec<Call>>,
    }

    impl Replay {
        /// Builds one replay around an exact ordinary result.
        fn new(result: Result<Completion, Error>) -> Self {
            Self {
                result,
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl Runner for Replay {
        fn run(&self, arguments: &[&str]) -> Result<Completion, Error> {
            self.calls.borrow_mut().push(Call::Repository(
                arguments
                    .iter()
                    .map(|argument| (*argument).to_owned())
                    .collect(),
            ));
            self.result.clone()
        }

        fn run_with_index(
            &self,
            index_file: &Path,
            arguments: &[&str],
        ) -> Result<Completion, Error> {
            self.calls.borrow_mut().push(Call::Indexed(
                index_file.to_path_buf(),
                arguments
                    .iter()
                    .map(|argument| (*argument).to_owned())
                    .collect(),
            ));
            self.result.clone()
        }
    }

    /// A runner rooted at one scenario repository.
    fn runner(repo: &Repo) -> ProcessRunner {
        ProcessRunner::new(repo.path().to_path_buf())
    }

    /// The command error and completion rendering contracts.
    mod display {
        use super::super::{Completion, Error};
        use core::num::NonZeroI32;

        #[test]
        fn renders_every_command_error() {
            assert_eq!(
                Error::Spawn {
                    arguments: vec!["status".to_owned()],
                    detail: "not executable".to_owned(),
                }
                .to_string(),
                "git status could not run: not executable"
            );
            assert_eq!(
                Error::Failed {
                    arguments: vec!["status".to_owned()],
                    completion: "was terminated".to_owned(),
                }
                .to_string(),
                "git status was terminated"
            );
            assert_eq!(
                Error::Encoding {
                    arguments: vec!["show".to_owned()],
                }
                .to_string(),
                "git show produced output outside UTF-8"
            );
        }

        #[test]
        fn renders_every_completion() {
            let one: i32 = 1;
            assert_eq!(
                Completion::Succeeded {
                    stdout: String::new(),
                }
                .to_string(),
                "succeeded"
            );
            assert_eq!(
                Completion::Refused {
                    code: NonZeroI32::new(one).expect("one is non-zero"),
                    stderr: "missing".to_owned(),
                }
                .to_string(),
                "exited 1: missing"
            );
            assert_eq!(
                Completion::Signalled.to_string(),
                "was terminated by a signal"
            );
        }
    }

    mod run {
        use super::super::{Completion, ProcessRunner, Runner as _};
        use super::{Linear, runner};

        /// The exit code Git uses for an unresolvable revision.
        const UNRESOLVABLE_CODE: i32 = 1;

        /// The exit code Git uses for a fatal usage failure.
        const FATAL_CODE: i32 = 128;

        #[test]
        fn captures_the_verbatim_output_of_a_successful_call() {
            let linear = Linear::build().expect("the scenario must build");
            let git = runner(&linear.repo);
            assert_eq!(git.directory(), linear.repo.path());
            let completion = git.run(&["rev-parse", "HEAD"]).expect("the call must run");
            assert_eq!(
                completion,
                Completion::Succeeded {
                    stdout: format!("{}\n", linear.second)
                }
            );
        }

        #[test]
        fn reports_the_exit_code_of_a_refused_call() {
            let linear = Linear::build().expect("the scenario must build");
            let completion = runner(&linear.repo)
                .run(&["rev-parse", "--verify", "--quiet", "refs/heads/absent"])
                .expect("the call must run");
            let Completion::Refused { code, .. } = completion else {
                panic!("an unresolvable revision must exit non-zero: {completion:?}");
            };
            assert_eq!(code.get(), UNRESOLVABLE_CODE);
        }

        #[test]
        fn reports_a_missing_working_directory_as_a_refusal() {
            let linear = Linear::build().expect("the scenario must build");
            let absent = linear.repo.path().join("absent-directory");
            let completion = ProcessRunner::new(absent)
                .run(&["rev-parse", "HEAD"])
                .expect("the call must run");
            let Completion::Refused { code, .. } = completion else {
                panic!("a missing working directory must exit non-zero: {completion:?}");
            };
            assert_eq!(code.get(), FATAL_CODE);
        }

        #[test]
        fn reports_an_invalid_working_path_as_a_spawn_failure() {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;
            use std::path::PathBuf;

            let invalid = PathBuf::from(OsString::from_vec(b"invalid\0path".to_vec()));
            let error = ProcessRunner::new(invalid)
                .run(&["status"])
                .expect_err("a path containing NUL cannot reach a child process");
            assert!(matches!(error, super::super::Error::Spawn { .. }));
        }

        #[test]
        fn refuses_successful_output_outside_utf8() {
            let linear = Linear::build().expect("the scenario must build");
            let error = runner(&linear.repo)
                .run(&["-c", "alias.invalid=!printf '\\377'", "invalid"])
                .expect_err("invalid UTF-8 output must refuse");
            assert!(matches!(error, super::super::Error::Encoding { .. }));
        }

        #[test]
        fn classifies_a_signalled_process() {
            use std::os::unix::process::ExitStatusExt as _;
            use std::process::{ExitStatus, Output};

            let output = Output {
                status: ExitStatus::from_raw(9),
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
            assert_eq!(
                ProcessRunner::classify(output, &["status"]),
                Ok(Completion::Signalled)
            );
        }
    }

    mod run_cancellable {
        use super::super::{GitCancellation, GitInvocation, Runner};
        use super::{Call, Completion, Error, Replay};
        use crate::process::{
            Cancellation, CancellationCause, CancellationSnapshot, ChildExecution,
            materialize_cancellation_poison,
        };
        use std::path::Path;

        #[test]
        fn refuses_a_prestart_interruption_without_running_git() {
            let runner = Replay::new(Ok(Completion::Signalled));
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let execution = runner
                .run_cancellable(&["rev-parse", "HEAD"], &cancellation)
                .expect("prestart interruption must be an owned outcome");

            assert!(execution.is_cancelled());
            assert!(execution.completed().is_none());
            let ChildExecution::Cancelled(evidence) = execution.0 else {
                panic!("prestart interruption must not complete Git")
            };
            assert_eq!(
                evidence,
                GitCancellation {
                    invocation: GitInvocation::Repository {
                        arguments: vec!["rev-parse".to_owned(), "HEAD".to_owned()],
                    },
                    snapshot: CancellationSnapshot::Requested(CancellationCause::Interrupt),
                }
            );
            assert!(runner.calls.borrow().is_empty());
        }

        #[test]
        fn retains_each_prestart_snapshot_and_repeated_interrupt_is_idempotent() {
            for (cancellation, expected) in [
                (
                    {
                        let cancellation = Cancellation::new();
                        cancellation.request();
                        cancellation
                    },
                    CancellationSnapshot::Requested(CancellationCause::FailFast),
                ),
                (
                    {
                        let cancellation = Cancellation::new();
                        cancellation.interrupt();
                        cancellation.interrupt();
                        cancellation
                    },
                    CancellationSnapshot::Requested(CancellationCause::Interrupt),
                ),
                (
                    {
                        let cancellation = Cancellation::new();
                        materialize_cancellation_poison(&cancellation);
                        cancellation
                    },
                    CancellationSnapshot::Poisoned,
                ),
            ] {
                let runner = Replay::new(Ok(Completion::Signalled));

                let execution = runner
                    .run_cancellable(&["status"], &cancellation)
                    .expect("closed admission must retain exact evidence");

                let ChildExecution::Cancelled(evidence) = execution.0 else {
                    panic!("closed admission must not complete Git")
                };
                assert_eq!(
                    evidence,
                    GitCancellation {
                        invocation: GitInvocation::Repository {
                            arguments: vec!["status".to_owned()],
                        },
                        snapshot: expected,
                    }
                );
                assert!(runner.calls.borrow().is_empty());
            }
        }

        #[test]
        fn preserves_one_natural_completion_from_an_open_snapshot() {
            let expected = Completion::Succeeded {
                stdout: "exact stdout\n".to_owned(),
            };
            let runner = Replay::new(Ok(expected.clone()));

            let execution = runner
                .run_cancellable(&["show", "HEAD:file"], &Cancellation::new())
                .expect("the ordinary completion must remain exact");

            assert!(!execution.is_cancelled());
            assert_eq!(execution.completed(), Some(&expected));
            assert_eq!(
                runner.calls.borrow().as_slice(),
                [Call::Repository(vec![
                    "show".to_owned(),
                    "HEAD:file".to_owned()
                ])]
            );
        }

        #[test]
        fn preserves_an_exact_ordinary_refusal() {
            let expected = Error::Encoding {
                arguments: vec!["show".to_owned(), "HEAD:file".to_owned()],
            };
            let runner = Replay::new(Err(expected.clone()));

            let error = runner
                .run_cancellable(&["show", "HEAD:file"], &Cancellation::new())
                .expect_err("the ordinary refusal must remain authoritative");

            assert_eq!(error, expected);
            assert_eq!(runner.calls.borrow().len(), 1);
        }

        #[test]
        fn a_request_after_default_dispatch_does_not_relabel_completion() {
            /// One injected ordinary call that interrupts after admission.
            #[derive(Debug)]
            struct Interrupting<'cancellation>(&'cancellation Cancellation);

            impl Runner for Interrupting<'_> {
                fn run(&self, _arguments: &[&str]) -> Result<Completion, Error> {
                    self.0.interrupt();
                    Ok(Completion::Succeeded {
                        stdout: "natural".to_owned(),
                    })
                }

                fn run_with_index(
                    &self,
                    _index_file: &Path,
                    arguments: &[&str],
                ) -> Result<Completion, Error> {
                    self.run(arguments)
                }
            }

            let cancellation = Cancellation::new();

            let execution = Interrupting(&cancellation)
                .run_cancellable(&["status"], &cancellation)
                .expect("the natural completion must remain authoritative");

            assert_eq!(
                execution.completed(),
                Some(&Completion::Succeeded {
                    stdout: "natural".to_owned(),
                })
            );
            assert_eq!(cancellation.cause(), Some(CancellationCause::Interrupt));
        }
    }

    mod run_with_index {
        use super::super::Runner as _;
        use super::{Linear, runner};
        use fixture_harness::scenario::modify_tracked;
        use tempfile::TempDir;

        #[test]
        fn stages_into_the_supplied_index_and_leaves_the_real_index_alone() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let index_root = TempDir::new().expect("the index root must be created");
            let index_file = index_root.path().join("owned-index");
            let git = runner(&linear.repo);
            for arguments in [
                ["read-tree", "HEAD"].as_slice(),
                ["add", "--all"].as_slice(),
            ] {
                git.run_with_index(&index_file, arguments)
                    .expect("the snapshot step must run");
            }
            assert_eq!(
                linear
                    .repo
                    .git(&["status", "--porcelain=v1"])
                    .expect("the status must run"),
                " M alpha.txt",
                "the real index must stay untouched"
            );
        }
    }

    mod run_with_index_cancellable {
        use super::super::{GitCancellation, GitInvocation, Runner as _};
        use super::{Call, Completion, Replay};
        use crate::process::{
            Cancellation, CancellationCause, CancellationSnapshot, ChildExecution,
        };
        use std::path::PathBuf;

        #[test]
        fn retains_the_exact_indexed_invocation_without_running_git() {
            let runner = Replay::new(Ok(Completion::Signalled));
            let index_file = PathBuf::from("/owned/index");
            let cancellation = Cancellation::new();
            cancellation.request();

            let execution = runner
                .run_with_index_cancellable(&index_file, &["read-tree", "HEAD"], &cancellation)
                .expect("prestart cancellation must be an owned outcome");

            let ChildExecution::Cancelled(evidence) = execution.0 else {
                panic!("prestart cancellation must not complete Git")
            };
            assert_eq!(
                evidence,
                GitCancellation {
                    invocation: GitInvocation::Indexed {
                        index_file,
                        arguments: vec!["read-tree".to_owned(), "HEAD".to_owned()],
                    },
                    snapshot: CancellationSnapshot::Requested(CancellationCause::FailFast),
                }
            );
            assert!(runner.calls.borrow().is_empty());
        }

        #[test]
        fn preserves_one_natural_indexed_completion() {
            let expected = Completion::Succeeded {
                stdout: "tree\n".to_owned(),
            };
            let runner = Replay::new(Ok(expected.clone()));
            let index_file = PathBuf::from("/owned/index");

            let execution = runner
                .run_with_index_cancellable(&index_file, &["write-tree"], &Cancellation::new())
                .expect("the ordinary completion must remain exact");

            assert_eq!(execution.completed(), Some(&expected));
            assert_eq!(
                runner.calls.borrow().as_slice(),
                [Call::Indexed(index_file, vec!["write-tree".to_owned()])]
            );
        }
    }

    #[cfg(not(unix))]
    mod non_unix_cancellable_shape {
        use super::super::Runner as _;
        use super::{Completion, Replay};
        use crate::process::Cancellation;

        #[test]
        fn refuses_before_start_without_a_platform_specific_branch() {
            let runner = Replay::new(Ok(Completion::Signalled));
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let execution = runner
                .run_cancellable(&["status"], &cancellation)
                .expect("the platform-neutral default must retain cancellation");

            assert!(execution.is_cancelled());
            assert!(execution.completed().is_none());
            assert!(runner.calls.borrow().is_empty());
        }
    }

    mod output {
        use super::super::output;
        use super::{Error, FixedRunner, Linear, runner};

        #[test]
        fn returns_the_output_of_a_successful_call() {
            let linear = Linear::build().expect("the scenario must build");
            let text = output(&runner(&linear.repo), &["rev-parse", "HEAD"])
                .expect("the call must succeed");
            assert_eq!(text, linear.second);
        }

        #[test]
        fn refuses_a_non_zero_exit() {
            let linear = Linear::build().expect("the scenario must build");
            let error = output(
                &runner(&linear.repo),
                &["rev-parse", "--verify", "--quiet", "refs/heads/absent"],
            )
            .expect_err("an unresolvable revision must refuse");
            assert!(
                error.to_string().contains("exited 1"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_signalled_call() {
            let error = output(
                &FixedRunner(Ok(super::super::Completion::Signalled)),
                &["status"],
            )
            .expect_err("a signal is not successful output");
            assert!(matches!(error, Error::Failed { .. }));
        }

        #[test]
        fn retains_a_runner_error() {
            let expected = Error::Encoding {
                arguments: vec!["show".to_owned()],
            };
            assert_eq!(
                output(&FixedRunner(Err(expected.clone())), &["show"]),
                Err(expected)
            );
        }
    }

    mod probe {
        use super::super::probe;
        use super::{Error, FixedRunner, Linear, runner};

        #[test]
        fn returns_the_output_of_a_successful_call() {
            let linear = Linear::build().expect("the scenario must build");
            let answer = probe(&runner(&linear.repo), &["rev-parse", "HEAD"])
                .expect("the call must run")
                .expect("the revision must resolve");
            assert_eq!(answer, linear.second);
        }

        #[test]
        fn reports_a_non_zero_exit_as_an_answer() {
            let linear = Linear::build().expect("the scenario must build");
            let answer = probe(
                &runner(&linear.repo),
                &["rev-parse", "--verify", "--quiet", "refs/heads/absent"],
            )
            .expect("the call must run");
            assert_eq!(answer, None);
        }

        #[test]
        fn refuses_a_signalled_call() {
            let error = probe(
                &FixedRunner(Ok(super::super::Completion::Signalled)),
                &["status"],
            )
            .expect_err("a signal is not a probe answer");
            assert!(matches!(error, Error::Failed { .. }));
        }

        #[test]
        fn retains_a_runner_error() {
            let expected = Error::Encoding {
                arguments: vec!["show".to_owned()],
            };
            assert_eq!(
                probe(&FixedRunner(Err(expected.clone())), &["show"]),
                Err(expected)
            );
        }
    }

    mod verbatim {
        use super::super::{Completion, verbatim};
        use super::{Error, FixedRunner};
        use core::num::NonZeroI32;

        #[test]
        fn preserves_success_and_classifies_every_refusal() {
            let text = "source with a trailing newline\n";
            let success = verbatim(
                &FixedRunner(Ok(Completion::Succeeded {
                    stdout: text.to_owned(),
                })),
                &["show"],
            )
            .expect("the call must run");
            assert_eq!(success.as_deref(), Some(text));

            let code: i32 = 1;
            let refused = verbatim(
                &FixedRunner(Ok(Completion::Refused {
                    code: NonZeroI32::new(code).expect("one is non-zero"),
                    stderr: "absent".to_owned(),
                })),
                &["show"],
            )
            .expect("a non-zero exit is a verbatim answer");
            assert_eq!(refused, None);

            let signal = verbatim(&FixedRunner(Ok(Completion::Signalled)), &["show"])
                .expect_err("a signal is not a verbatim answer");
            assert!(matches!(signal, Error::Failed { .. }));
        }

        #[test]
        fn retains_a_runner_error() {
            let expected = Error::Encoding {
                arguments: vec!["show".to_owned()],
            };
            assert_eq!(
                verbatim(&FixedRunner(Err(expected.clone())), &["show"]),
                Err(expected)
            );
        }
    }

    mod class {
        use super::super::Error;
        use crate::failure::FailureClass;

        #[test]
        fn reports_every_runner_failure_as_an_external_tool_failure() {
            let error = Error::Encoding {
                arguments: vec!["rev-parse".to_owned()],
            };
            assert_eq!(error.class(), FailureClass::Tooling);
        }
    }
}
