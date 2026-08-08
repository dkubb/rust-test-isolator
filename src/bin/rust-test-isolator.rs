//! Thin binary entrypoint for `rust-test-isolator`.
//!
//! The binary parses the command surface and refuses: no verification
//! mode is implemented yet, so every parsed invocation reports itself
//! unimplemented and exits with the refusal's typed code so nothing
//! can mistake it for working (PLAN Stage 0.2 acceptance).

#![forbid(unsafe_code)]
#![expect(
    clippy::implicit_return,
    reason = "entrypoint uses expression tails for readability"
)]
#![expect(
    clippy::print_stderr,
    reason = "user-facing diagnostics go to stderr by design; stdout is reserved for JSONL"
)]

use clap::Parser as _;
use rust_test_isolator::cli::Cli;
use rust_test_isolator::failure::Failure;
use std::process::ExitCode;
// The source-discovery dependencies are library concerns; the thin
// binary links them only through the library crate.
#[cfg(test)]
use fixture_harness as _;
use proc_macro2 as _;
#[cfg(test)]
use proptest as _;
use serde as _;
use serde_json as _;
use syn as _;
use tempfile as _;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let refusal = Failure::NotImplemented { mode: cli.mode() };
    eprintln!("{refusal}");
    ExitCode::from(refusal.exit_code())
}
