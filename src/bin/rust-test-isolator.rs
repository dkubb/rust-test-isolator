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

use clap::Parser as _;
use core::num::NonZeroUsize;
use rust_test_isolator::cli::Cli;
use rust_test_isolator::failure::{ExitStatus, FailureClass, USAGE_EXIT_CODE};
use rust_test_isolator::model::task::JobLimit;
use rust_test_isolator::pipeline::{self, Request};
use std::env;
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

/// The job limit used when the platform reports no parallelism.
const SERIAL: NonZeroUsize = NonZeroUsize::MIN;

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
    let Ok(directory) = env::current_dir() else {
        eprintln!("rust-test-isolator: the current directory could not be read");
        return ExitCode::from(ExitStatus::Failed(FailureClass::Repository).code());
    };
    let request = Request {
        selector: cli.selector.clone(),
        mode: cli.mode(),
        jobs: limit,
        fail_fast: cli.fail_fast,
        verbose: cli.verbose,
    };
    match pipeline::run(&request, &directory) {
        Ok(report) => {
            print!("{}", report.events);
            eprint!("{}", report.summary);
            ExitCode::from(report.status.code())
        }
        Err(failure) => {
            eprintln!("rust-test-isolator: {failure}");
            ExitCode::from(failure.exit_status().code())
        }
    }
}
