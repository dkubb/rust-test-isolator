//! Thin binary entrypoint for `rust-test-isolator`.
//!
//! The binary parses the command surface, runs the pipeline from the
//! current directory, and writes the two streams IDEA Section 5.8
//! separates: JSONL on standard output and the human rendering on
//! standard error. The process exit code is the typed status the
//! pipeline computed, so an embedding caller never has to parse prose
//! to learn what happened.

#![forbid(unsafe_code)]
#![expect(
    clippy::implicit_return,
    reason = "entrypoint uses expression tails for readability"
)]
#![expect(
    clippy::print_stderr,
    reason = "user-facing diagnostics go to stderr by design"
)]
#![expect(
    clippy::print_stdout,
    reason = "the JSONL contract of IDEA Section 5.8 is stdout"
)]

#[path = "rust-test-isolator/interrupt.rs"]
mod interrupt;

use clap::Parser as _;
use core::num::NonZeroUsize;
use rust_test_isolator::cli::Cli;
use rust_test_isolator::failure::{ExitStatus, USAGE_EXIT_CODE};
use rust_test_isolator::model::task::JobLimit;
use rust_test_isolator::pipeline::{self, Report, Request};
use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
// The source-discovery dependencies are library concerns; the thin
// binary links them only through the library crate.
#[cfg(test)]
use fixture_harness as _;
use proc_macro2 as _;
#[cfg(test)]
use proptest as _;
#[cfg(unix)]
use rustix::fs::Mode as FileMode;
#[cfg(unix)]
use rustix::process::umask;
use serde as _;
use serde_json as _;
use syn as _;
use tempfile as _;
use toml as _;

/// The job limit used when the platform reports no parallelism.
const SERIAL: NonZeroUsize = NonZeroUsize::MIN;

/// The exact terminal bytes and status emitted by the binary.
struct OutputProjection {
    /// Human output followed by any typed diagnostic.
    diagnostics: String,
    /// Canonical JSONL for standard output.
    events: String,
    /// The process status selected by the typed pipeline result.
    status: ExitStatus,
}

/// Projects one typed pipeline result into the binary's two streams.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the private projection boundary has an exact owner-local ordering oracle"
    )
)]
fn project(result: Result<Report, pipeline::Error>) -> OutputProjection {
    match result {
        Ok(report) => OutputProjection {
            events: report.events,
            diagnostics: report.summary,
            status: report.status,
        },
        Err(failure) => {
            let (events, mut diagnostics) = failure.terminal_report().map_or_else(
                || (String::new(), String::new()),
                |report| (report.events.clone(), report.summary.clone()),
            );
            diagnostics.push_str("rust-test-isolator: ");
            diagnostics.push_str(&failure.to_string());
            diagnostics.push('\n');
            OutputProjection {
                events,
                diagnostics,
                status: failure.exit_status(),
            }
        }
    }
}

/// Runs from one explicitly acquired or refused process current directory.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the seam permits an exact current-directory refusal oracle in tests"
    )
)]
fn run_from_current_directory(
    request: &Request,
    directory: io::Result<PathBuf>,
) -> Result<Report, pipeline::Error> {
    directory.map_or_else(
        |source| Err(pipeline::current_directory_failure(request, source.kind())),
        |current_directory| interrupt::run(request, &current_directory),
    )
}

fn main() -> ExitCode {
    #[cfg(unix)]
    let _previous_creation_mask = umask(FileMode::from_raw_mode(0o077));
    let cli = Cli::parse();
    let jobs = cli
        .jobs
        .unwrap_or_else(|| thread::available_parallelism().unwrap_or(SERIAL));
    let Ok(limit) = JobLimit::new(jobs) else {
        eprintln!("rust-test-isolator: --jobs {jobs} is outside the supported range");
        return ExitCode::from(USAGE_EXIT_CODE);
    };
    let request = Request {
        selector: cli.effective_selector(),
        functions: cli.functions.clone(),
        all_functions: cli.all_functions,
        mode: cli.workflow(),
        jobs: limit,
        fail_fast: cli.fail_fast,
        verbose: cli.verbose,
    };
    let result = run_from_current_directory(&request, env::current_dir());
    let output = project(result);
    print!("{}", output.events);
    eprint!("{}", output.diagnostics);
    ExitCode::from(output.status.code())
}

#[cfg(test)]
#[expect(
    clippy::inline_modules,
    reason = "the thin binary keeps its single owner-local projection oracle inline"
)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the invariant"
)]
mod tests {
    use super::{project, run_from_current_directory};
    use core::num::NonZeroUsize;
    use rust_test_isolator::cli::Workflow;
    use rust_test_isolator::failure::{ExitStatus, FailureClass};
    use rust_test_isolator::model::task::JobLimit;
    use rust_test_isolator::pipeline::{Error, Report, Request};
    use std::io;
    use std::path::PathBuf;

    #[test]
    fn emits_terminal_evidence_before_the_cleanup_diagnostic() {
        let report = Report {
            events: "{\"event\":\"run_summary\"}\n".to_owned(),
            summary: "terminal human report\n".to_owned(),
            status: ExitStatus::Failed(FailureClass::Repository),
        };
        let error = Error::Cleanup {
            path: PathBuf::from("/tmp/retained"),
            detail: "denied".to_owned(),
            report: Box::new(report),
        };

        let output = project(Err(error));

        assert_eq!(output.events, "{\"event\":\"run_summary\"}\n");
        assert_eq!(
            output.diagnostics,
            "terminal human report\n\
             rust-test-isolator: the invocation-owned output root \
             /tmp/retained could not be removed: denied\n"
        );
        assert_eq!(output.status, ExitStatus::Failed(FailureClass::Repository));
    }

    #[test]
    fn emits_taskless_json_when_the_current_directory_cannot_be_read() {
        let request = Request {
            selector: Some("HEAD".to_owned()),
            functions: Vec::new(),
            all_functions: false,
            mode: Workflow::Test,
            jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
            fail_fast: false,
            verbose: false,
        };

        let output = project(run_from_current_directory(
            &request,
            Err(io::Error::from(io::ErrorKind::NotFound)),
        ));
        let event: serde_json::Value = serde_json::from_str(output.events.trim())
            .expect("the taskless current-directory event must parse");

        let observed = ["/event", "/failure/stage", "/failure/class"]
            .map(|pointer| event.pointer(pointer).and_then(serde_json::Value::as_str));
        assert_eq!(
            observed,
            [
                Some("invocation_failure"),
                Some("preflight"),
                Some("repository"),
            ]
        );
        assert!(
            event
                .get("retained_artifacts")
                .and_then(serde_json::Value::as_array)
                .is_some_and(Vec::is_empty)
        );
        assert_eq!(output.status, ExitStatus::Failed(FailureClass::Repository));
    }
}
