//! Translate command-line requests and reports at the process boundary.

extern crate alloc;

use alloc::collections::BTreeMap;
use core::fmt;
use core::num::{NonZeroUsize, ParseIntError};
use core::slice::Iter;
use rust_test_isolator::checkout::CheckoutError;
use rust_test_isolator::execution::{ExecutionError, OracleRequest};
use rust_test_isolator::format_error_chain;
use rust_test_isolator::nominal::NominalError;
use serde_json::Value;
use std::io::{self, Write as _};
use std::path::Path;
use std::process::{ExitCode, Termination};

/// Conflicting or duplicate CLI mode-toggle flag group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "used inside CliError shared only with main.rs"
)]
pub(super) enum ToggleConflict {
    /// `--coverage` / `--no-coverage` specified more than once.
    Coverage,
    /// `--fast` conflicted with `--coverage` or `--no-coverage`.
    FastCoverage,
    /// `--fast` conflicted with `--mutate` or `--no-mutate`.
    FastMutate,
    /// `--mutate` / `--no-mutate` specified more than once.
    Mutate,
}

impl fmt::Display for ToggleConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match *self {
            Self::Coverage => "--coverage / --no-coverage",
            Self::FastCoverage => "--fast / --coverage / --no-coverage",
            Self::FastMutate => "--fast / --mutate / --no-mutate",
            Self::Mutate => "--mutate / --no-mutate",
        })
    }
}

/// Recognized single-occurrence CLI flag supplied more than once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "used inside CliError shared only with main.rs"
)]
pub(super) enum RepeatedFlag {
    /// Repeated `--fail-fast`.
    FailFast,
    /// Repeated `--jobs`.
    Jobs,
    /// Repeated `--json`.
    Json,
    /// Repeated `--verbose`.
    Verbose,
}

impl fmt::Display for RepeatedFlag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match *self {
            Self::FailFast => "--fail-fast",
            Self::Jobs => "--jobs",
            Self::Json => "--json",
            Self::Verbose => "--verbose",
        })
    }
}

/// Failure parsing CLI arguments or running a top-level subprocess or foreground command.
#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "CliError is the CLI boundary error type shared only with main.rs"
)]
pub(super) enum CliError {
    /// Checkout supervision or root discovery failed.
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    /// Duplicate or contradictory mode toggle flags were supplied.
    #[error("duplicate or conflicting {conflict}")]
    ConflictingToggle {
        /// Closed toggle group that conflicted.
        conflict: ToggleConflict,
    },
    /// Repeated single-occurrence CLI flag.
    #[error("duplicate {flag}")]
    DuplicateFlag {
        /// Repeated CLI flag.
        flag: RepeatedFlag,
    },
    /// Exact duplicate `--function FILE QUALIFIED_NAME` selector supplied more than once.
    #[error("duplicate --function selector at occurrence {occurrence}")]
    DuplicateFunction {
        /// 1-based `--function` occurrence index that duplicated an earlier selector.
        occurrence: usize,
    },
    /// Empty Git revision string was supplied.
    #[error("empty Git reference")]
    EmptyGitReference,
    /// Mutation oracle or Verus Cargo proxy failed.
    #[error(transparent)]
    Execution(#[from] ExecutionError),
    /// `--function` lacked valid `FILE` and `QUALIFIED_NAME` arguments.
    #[error("expected --function FILE QUALIFIED_NAME")]
    ExpectedFunctionArgs,
    /// `--jobs` lacked its integer value argument.
    #[error("expected --jobs N")]
    ExpectedJobsValue,
    /// `--jobs` argument was not a positive integer.
    #[error("expected positive integer for --jobs")]
    InvalidJobsValue {
        /// Underlying integer parse error.
        #[source]
        source: ParseIntError,
    },
    /// Process CLI arguments contained non-UTF-8 OS strings.
    #[error("RTI arguments must be valid UTF-8")]
    InvalidUtf8Arguments,
    /// Writing CLI output failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Serializing the JSON report failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Parent evidence capture or Verus expansion proxy failed.
    #[error(transparent)]
    Nominal(#[from] NominalError),
    /// Internal `__oracle` callback did not receive its three positional arguments.
    #[error("__oracle requires a run directory, phase and key")]
    OracleArgsRequired,
    /// Internal `__parallel` coordinator did not receive its single run-directory argument.
    #[error("__parallel requires a run directory")]
    ParallelArgsRequired,
    /// CLI arguments violated the supported usage grammar.
    #[error(
        "expected rti [--json] [--verbose] [--jobs N] [--fail-fast] [--fast | [--coverage | --no-coverage] [--mutate | --no-mutate]] [COMMIT | A..B | A..], --function FILE QUALIFIED_NAME [--function FILE QUALIFIED_NAME ...], or --all-functions"
    )]
    Usage,
}

/// The result of one invocation, including errors that must be printed before exit.
#[derive(Debug)]
#[expect(
    clippy::field_scoped_visibility_modifiers,
    clippy::redundant_pub_crate,
    reason = "the parent entry point wraps results from each native subprocess role"
)]
pub(super) struct Invocation(pub(super) Result<ExitCode, CliError>);

impl Termination for Invocation {
    fn report(self) -> ExitCode {
        match self.0 {
            Ok(status) => status,
            Err(error) => {
                let _diagnostic = writeln!(io::stderr().lock(), "{}", format_error_chain(&error));
                ExitCode::from(2)
            }
        }
    }
}

/// Foreground output format selected by CLI flags.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputMode {
    /// Human-readable summary report on stdout.
    Human {
        /// Print skipped-file diagnostics alongside the summary.
        verbose: bool,
    },
    /// Machine-readable JSON report on stdout.
    Json,
}

/// Parsed foreground CLI flags and scope request.
#[derive(Debug)]
struct ParsedArgs<'args> {
    /// Execution mode forwarded to the driver.
    mode: super::driver::ExecutionMode,
    /// Foreground stdout rendering format.
    output: OutputMode,
    /// Scope selected by the caller.
    request: super::driver::Request<'args>,
}

/// Parse one positive `--jobs` worker count.
fn parse_jobs(raw: &str) -> Result<NonZeroUsize, CliError> {
    raw.parse::<NonZeroUsize>()
        .map_err(|source| CliError::InvalidJobsValue { source })
}

/// Record one single-occurrence boolean CLI flag, rejecting repeats.
const fn set_flag(slot: &mut bool, flag: RepeatedFlag) -> Result<(), CliError> {
    if *slot {
        return Err(CliError::DuplicateFlag { flag });
    }
    *slot = true;
    Ok(())
}

/// Record one `--flag` / `--no-flag` toggle, rejecting duplicate or contradictory spellings.
const fn set_toggle(
    slot: &mut Option<bool>,
    value: bool,
    conflict: ToggleConflict,
) -> Result<(), CliError> {
    if slot.is_some() {
        return Err(CliError::ConflictingToggle { conflict });
    }
    *slot = Some(value);
    Ok(())
}

/// Parse and record one `--function FILE QUALIFIED_NAME` selector occurrence.
fn parse_function_arg<'args>(
    arguments: &mut Iter<'args, String>,
    selection: &mut Option<super::driver::Request<'args>>,
    function_occurrences: &mut usize,
) -> Result<(), CliError> {
    use super::driver::{FunctionSelector, FunctionSelectors, Request};

    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow existing FunctionSelectors mutably without ref patterns"
    )]
    let existing = match selection {
        None => None,
        Some(Request::Functions(selectors)) => Some(selectors),
        Some(Request::AllFunctions | Request::Diff(_)) => return Err(CliError::Usage),
    };
    let (Some(file), Some(identity)) = (arguments.next(), arguments.next()) else {
        return Err(CliError::ExpectedFunctionArgs);
    };
    for value in [file, identity] {
        if value.starts_with('-') {
            return Err(CliError::ExpectedFunctionArgs);
        }
    }
    let selector = FunctionSelector::try_new(file, identity)
        .map_err(|_empty| CliError::ExpectedFunctionArgs)?;
    *function_occurrences = function_occurrences.wrapping_add(1);
    if let Some(selectors) = existing {
        if !selectors.insert(selector) {
            return Err(CliError::DuplicateFunction {
                occurrence: *function_occurrences,
            });
        }
    } else {
        *selection = Some(Request::Functions(FunctionSelectors::single(selector)));
    }
    Ok(())
}

/// Parse foreground CLI flags and selection arguments.
fn parse_run_args(args: &[String]) -> Result<ParsedArgs<'_>, CliError> {
    use super::driver::{ExecutionMode, Request};

    let mut json = false;
    let mut verbose = false;
    let mut jobs = None;
    let mut fail_fast = false;
    let mut coverage_flag: Option<bool> = None;
    let mut mutate_flag: Option<bool> = None;
    let mut selection = None;
    let mut function_occurrences: usize = 0;
    let mut arguments = args.iter();
    while let Some(arg) = arguments.next() {
        match arg.as_str() {
            "--json" => set_flag(&mut json, RepeatedFlag::Json)?,
            "--verbose" => set_flag(&mut verbose, RepeatedFlag::Verbose)?,
            "--fail-fast" => set_flag(&mut fail_fast, RepeatedFlag::FailFast)?,
            "--jobs" => {
                if jobs.is_some() {
                    return Err(CliError::DuplicateFlag {
                        flag: RepeatedFlag::Jobs,
                    });
                }
                let raw = arguments.next().ok_or(CliError::ExpectedJobsValue)?;
                jobs = Some(parse_jobs(raw)?);
            }
            arg_with_value if arg_with_value.starts_with("--jobs=") => {
                if jobs.is_some() {
                    return Err(CliError::DuplicateFlag {
                        flag: RepeatedFlag::Jobs,
                    });
                }
                jobs = Some(parse_jobs(arg_with_value.trim_start_matches("--jobs="))?);
            }
            "--fast" => {
                set_toggle(&mut coverage_flag, false, ToggleConflict::FastCoverage)?;
                set_toggle(&mut mutate_flag, false, ToggleConflict::FastMutate)?;
            }
            "--coverage" => set_toggle(&mut coverage_flag, true, ToggleConflict::Coverage)?,
            "--no-coverage" => set_toggle(&mut coverage_flag, false, ToggleConflict::Coverage)?,
            "--mutate" => set_toggle(&mut mutate_flag, true, ToggleConflict::Mutate)?,
            "--no-mutate" => set_toggle(&mut mutate_flag, false, ToggleConflict::Mutate)?,
            "--all-functions" => {
                if selection.is_some() {
                    return Err(CliError::Usage);
                }
                selection = Some(Request::AllFunctions);
            }
            "--function" => {
                parse_function_arg(&mut arguments, &mut selection, &mut function_occurrences)?;
            }
            reference => {
                if reference.is_empty() {
                    return Err(CliError::EmptyGitReference);
                }
                if reference.starts_with('-') || selection.is_some() {
                    return Err(CliError::Usage);
                }
                selection = Some(Request::Diff(Some(reference)));
            }
        }
    }
    let coverage = coverage_flag.unwrap_or_else(|| mutate_flag != Some(true));
    let mutate = mutate_flag.unwrap_or_else(|| coverage_flag != Some(true));
    let mode = match (coverage, mutate) {
        (true, then_mutate) => ExecutionMode::Coverage {
            fail_fast,
            jobs,
            then_mutate,
        },
        (false, false) => ExecutionMode::FastTests { fail_fast, jobs },
        (false, true) => ExecutionMode::MutationOnly { jobs },
    };
    let output = if json {
        OutputMode::Json
    } else {
        OutputMode::Human { verbose }
    };
    Ok(ParsedArgs {
        mode,
        output,
        request: selection.unwrap_or(Request::Diff(None)),
    })
}

/// Dispatch an oracle, parallel coordinator, or foreground check against the caller's source.
#[expect(
    clippy::redundant_pub_crate,
    reason = "only the parent binary dispatches CLI requests"
)]
pub(super) fn invoke(
    args: &[String],
    out: &mut impl io::Write,
    run: impl FnOnce(super::driver::Request<'_>, super::driver::ExecutionMode) -> Value,
    oracle: impl FnOnce(&Path, &OracleRequest) -> Result<(), CliError>,
    parallel: impl FnOnce(&Path) -> Result<ExitCode, CliError>,
    capture: impl FnOnce() -> Result<String, CliError>,
) -> Result<ExitCode, CliError> {
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "match the CLI argument slice by reference"
    )]
    match args {
        [entry, directory, phase, key] if entry == "__oracle" => {
            let request = OracleRequest::parse(phase, key)?;
            oracle(Path::new(directory), &request)?;
            return Ok(ExitCode::SUCCESS);
        }
        [entry, ..] if entry == "__oracle" => {
            return Err(CliError::OracleArgsRequired);
        }
        [entry, directory] if entry == "__parallel" => {
            return parallel(Path::new(directory));
        }
        [entry, ..] if entry == "__parallel" => {
            return Err(CliError::ParallelArgsRequired);
        }
        [entry] if entry == "--capture-parent" => {
            writeln!(out, "{}", capture()?)?;
            return Ok(ExitCode::SUCCESS);
        }
        [entry] if matches!(entry.as_str(), "--version" | "-V") => {
            writeln!(out, "rti {}", env!("CARGO_PKG_VERSION"))?;
            return Ok(ExitCode::SUCCESS);
        }
        [entry] if matches!(entry.as_str(), "--help" | "-h") => {
            writeln!(
                out,
                "Usage: rti [--json] [--verbose] [--jobs N] [--fail-fast] [--fast | [--coverage | --no-coverage] [--mutate | --no-mutate]] [COMMIT | A..B | A..]\n       rti [--json] [--verbose] [--jobs N] [--fail-fast] [--fast | [--coverage | --no-coverage] [--mutate | --no-mutate]] --function FILE QUALIFIED_NAME [--function FILE QUALIFIED_NAME ...]\n       rti [--json] [--verbose] [--jobs N] [--fail-fast] [--fast | [--coverage | --no-coverage] [--mutate | --no-mutate]] --all-functions\n       rti --capture-parent\n       rti --version\nWith no revision, check HEAD against the working source. By default runs coverage then mutation; pass --fast (or --no-coverage --no-mutate) for a fast test-only pass."
            )?;
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    let parsed = parse_run_args(args)?;
    let report = run(parsed.request, parsed.mode);
    match parsed.output {
        OutputMode::Json => {
            serde_json::to_writer(&mut *out, &report)?;
            writeln!(out)?;
        }
        OutputMode::Human { verbose } => write_summary(out, &report, verbose)?,
    }
    Ok(match report.get("status").and_then(Value::as_str) {
        Some("passed") => ExitCode::SUCCESS,
        Some("survived" | "failed") => ExitCode::FAILURE,
        _ => ExitCode::from(2),
    })
}

/// Format one mutant report row, highlighting surviving mutants with file, line, column, suites, and diff.
fn write_mutant_row(out: &mut impl io::Write, row: &Value) -> io::Result<()> {
    if row.get("closed").and_then(Value::as_bool) == Some(false)
        && let (Some(original), Some(replacement)) = (
            row.get("original").and_then(Value::as_str),
            row.get("replacement").and_then(Value::as_str),
        )
    {
        let file = row["file"].as_str().unwrap_or("unknown");
        let location = match (
            row.get("line").and_then(Value::as_u64),
            row.get("column").and_then(Value::as_u64),
        ) {
            (Some(line), Some(column)) => format!("{file}:{line}:{column}"),
            _ => file.to_owned(),
        };
        let suites = match (
            row.get("unit").and_then(Value::as_str),
            row.get("property").and_then(Value::as_str),
        ) {
            (Some("survived"), Some("survived")) => "unit/property",
            (Some("survived"), _) => "unit",
            (_, Some("survived")) => "property",
            _ => row["outcome"].as_str().unwrap_or("open"),
        };
        return writeln!(
            out,
            "SURVIVED {location} [{suites}] {} {}: {original} => {replacement}",
            row["id"].as_str().unwrap_or("unknown"),
            row["function"].as_str().unwrap_or("unknown"),
        );
    }
    write!(
        out,
        "{} {} {} ",
        row["id"].as_str().unwrap_or("unknown"),
        row["function"].as_str().unwrap_or("unknown"),
        row["outcome"].as_str().unwrap_or("unknown"),
    )?;
    if let Some(message) = row["detail"].as_str() {
        writeln!(out, "{message}")
    } else {
        writeln!(out, "{}", row["detail"])
    }
}

/// Count how many entries share each function identity across `scope`, falling back to `rows`.
fn coverage_function_counts<'report>(
    rows: &'report [Value],
    scope: Option<&'report [Value]>,
) -> BTreeMap<&'report str, usize> {
    let source = scope.filter(|entries| !entries.is_empty()).unwrap_or(rows);
    let mut counts: BTreeMap<&'report str, usize> = BTreeMap::new();
    for entry in source {
        if let Some(name) = entry["function"].as_str() {
            let count = counts.entry(name).or_insert(0);
            *count = count.wrapping_add(1);
        }
    }
    counts
}

/// Format human-readable coverage summary rows, qualifying colliding function names by file path.
fn write_coverage_rows(
    out: &mut impl io::Write,
    rows: &[Value],
    scope: Option<&[Value]>,
) -> io::Result<()> {
    let counts = coverage_function_counts(rows, scope);
    for row in rows {
        let status = if row["passed"].as_bool() == Some(true) {
            "covered"
        } else {
            "uncovered"
        };
        let function = row["function"].as_str().unwrap_or("unknown");
        let collides = counts.get(function).copied().unwrap_or(0) > 1;
        let label = match (collides, row["file"].as_str()) {
            (true, Some(file)) => format!("{function} in {file}"),
            _ => function.to_owned(),
        };
        let combined_ok = row["combined_passed"].as_bool() == Some(true);
        if row["visibility"].as_str() == Some("private") {
            let clients = row["covering_clients"].as_array().map_or(0, Vec::len);
            writeln!(
                out,
                "coverage {label} [private] {status} (clients={clients}, combined={combined_ok})",
            )?;
        } else {
            let unit_ok = row.pointer("/unit/covered").and_then(Value::as_bool) == Some(true);
            let prop_ok = row.pointer("/property/covered").and_then(Value::as_bool) == Some(true);
            writeln!(
                out,
                "coverage {label} {status} (unit={unit_ok}, property={prop_ok}, combined={combined_ok})",
            )?;
        }
    }
    Ok(())
}

/// Show the caller the selected source, survivors, and full event log.
fn write_summary(out: &mut impl io::Write, report: &Value, verbose: bool) -> io::Result<()> {
    writeln!(
        out,
        "RTI {} for {} (working tree {})",
        report["status"].as_str().unwrap_or("unknown"),
        report["selection"].as_str().unwrap_or("unknown"),
        report["working_tree"].as_str().unwrap_or("unknown")
    )?;
    if let Some(message) = report["error"].as_str() {
        writeln!(out, "{message}")?;
    }
    if verbose && let Some(rows) = report["skipped"].as_array() {
        for row in rows {
            writeln!(
                out,
                "skipped {} ({})",
                row["path"].as_str().unwrap_or("unknown"),
                row["reason"].as_str().unwrap_or("skipped"),
            )?;
        }
    }
    if let Some(tests) = report.get("tests").and_then(Value::as_object) {
        let passed = tests.get("passed").and_then(Value::as_bool) == Some(true);
        let unit = tests.get("unit_tests").and_then(Value::as_u64).unwrap_or(0);
        let prop = tests
            .get("property_tests")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        writeln!(
            out,
            "tests {} ({unit} unit, {prop} property)",
            if passed { "passed" } else { "failed" },
        )?;
        if let Some(missing) = tests.get("missing").and_then(Value::as_array) {
            for item in missing {
                if let Some(text) = item.as_str() {
                    writeln!(out, "  {text}")?;
                }
            }
        }
        if let Some(failures) = tests.get("failures").and_then(Value::as_array) {
            for failure in failures {
                writeln!(
                    out,
                    "  FAILED {}/{}: {}",
                    failure["package"].as_str().unwrap_or("unknown"),
                    failure["target"].as_str().unwrap_or("unknown"),
                    failure["output"].as_str().unwrap_or("test failure"),
                )?;
            }
        }
    }
    if let Some(rows) = report["coverage"].as_array() {
        let scope_rows = report["scope"].as_array().map(Vec::as_slice);
        write_coverage_rows(out, rows, scope_rows)?;
    }
    if let Some(rows) = report["zero_mutant_functions"].as_array() {
        for row in rows {
            writeln!(
                out,
                "zero-mutants {} ({}): {}",
                row["function"].as_str().unwrap_or("unknown"),
                row["file"].as_str().unwrap_or("unknown"),
                row["reason"].as_str().unwrap_or("no viable mutation sites"),
            )?;
        }
    }
    if let Some(rows) = report["mutants"].as_array() {
        for row in rows {
            write_mutant_row(out, row)?;
        }
    }
    if let Some(path) = report["events"].as_str() {
        writeln!(out, "Events: {path}")?;
    }
    Ok(())
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "these fixtures must produce valid UTF-8"
    )]
    #![expect(
        clippy::field_scoped_visibility_modifiers,
        reason = "only the sibling suites inspect these observations"
    )]
    use super::{CliError, invoke};
    use crate::driver::ExecutionMode;
    use proptest::test_runner::{Config, FileFailurePersistence};
    use serde_json::{Value, json};
    use std::io;
    use std::path::Path;
    use std::process::ExitCode;

    struct FailAfterWriter {
        remaining: usize,
    }

    pub(super) struct Response {
        pub(super) capture_called: bool,
        pub(super) code: Result<ExitCode, CliError>,
        pub(super) modes: Vec<ExecutionMode>,
        pub(super) oracle: Option<(String, super::OracleRequest)>,
        pub(super) output: String,
        pub(super) parallel: Option<String>,
        pub(super) selections: Vec<Option<String>>,
    }

    #[expect(
        clippy::missing_trait_methods,
        reason = "default Write forwarding methods delegate to write and flush"
    )]
    impl io::Write for FailAfterWriter {
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let Some(next) = self.remaining.checked_sub(buf.len()) else {
                let accepted = self.remaining;
                if accepted == 0 {
                    return Err(io::Error::other("write failed"));
                }
                self.remaining = 0;
                return Ok(accepted);
            };
            self.remaining = next;
            Ok(buf.len())
        }
    }

    /// Preserve reproducible property failures in the checkout's declared regression file.
    pub(super) fn cases() -> Config {
        Config {
            cases: 24,
            failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                "proptest-regressions/lib.txt",
            ))),
            ..Config::default()
        }
    }

    pub(super) fn sample(status: &str) -> Value {
        json!({
            "status": status,
            "selection": "fixture",
            "working_tree": "abc",
            "error": "diagnostic",
            "coverage": [
                {
                    "function": "pub_fn",
                    "visibility": "public",
                    "passed": true,
                    "combined_passed": true,
                    "unit": {"covered": true},
                    "property": {"covered": true}
                },
                {
                    "function": "priv_fn",
                    "visibility": "private",
                    "passed": false,
                    "combined_passed": false,
                    "covering_clients": []
                }
            ],
            "mutants": [{"id": "m", "function": "f", "outcome": "open", "detail": 42}],
            "events": "journal"
        })
    }

    pub(super) fn explicit(file: &str, identity: &str) {
        let report = sample("survived");
        for args in [
            vec!["--json", "--function", file, identity],
            vec!["--function", file, identity, "--json"],
        ] {
            let reply = request(&args, &report);
            assert_eq!(reply.code.expect("reported survivor"), ExitCode::FAILURE);
            assert_eq!(reply.selections, [Some(format!("{identity} in {file}"))]);
            assert_eq!(
                serde_json::from_str::<Value>(&reply.output).expect("JSON report"),
                report
            );
        }
        repeatable_explicit(file, identity, &report);
        for args in [
            vec!["--all-functions"],
            vec!["--json", "--all-functions"],
            vec!["--coverage", "--all-functions"],
            vec!["--no-mutate", "--all-functions"],
            vec!["--mutate", "--all-functions"],
            vec!["--no-coverage", "--all-functions"],
            vec!["--coverage", "--mutate", "--all-functions"],
            vec!["--no-coverage", "--no-mutate", "--all-functions"],
            vec!["--jobs", "2", "--coverage", "--all-functions"],
            vec!["--jobs=4", "--fail-fast", "--coverage", "--all-functions"],
        ] {
            let reply = request(&args, &report);
            assert_eq!(reply.code.expect("reported survivor"), ExitCode::FAILURE);
            assert_eq!(reply.selections, [Some("all-functions".to_owned())]);
        }
        for args in [
            vec!["--function", "", identity],
            vec!["--function", file, ""],
            vec!["--function", file],
            vec!["--function", file, identity, "HEAD"],
            vec!["--function", file, identity, "--all-functions"],
            vec!["--function", "--json", file, identity],
            vec!["--function", file, "--json", identity],
            vec!["--function", "--help", identity],
            vec!["--function", file, "--help"],
            vec!["HEAD", "--function", file, identity],
            vec!["--function", file, identity, "--function", file, identity],
            vec!["--all-functions", "--all-functions"],
            vec!["--all-functions", "HEAD"],
            vec!["--all-functions", "--function", file, identity],
            vec!["--coverage", "--coverage", "--all-functions"],
            vec!["--coverage", "--no-coverage", "--all-functions"],
            vec!["--no-coverage", "--no-coverage", "--all-functions"],
            vec!["--mutate", "--mutate", "--all-functions"],
            vec!["--mutate", "--no-mutate", "--all-functions"],
            vec!["--no-mutate", "--no-mutate", "--all-functions"],
            vec!["--verbose", "--verbose", "--all-functions"],
            vec!["--jobs"],
            vec!["--jobs", "0"],
            vec!["--jobs", "abc"],
            vec!["--jobs=0"],
            vec!["--jobs", "1", "--jobs", "2"],
            vec!["--fail-fast", "--fail-fast", "--all-functions"],
        ] {
            let invalid = request(&args, &report);
            let _rejected = invalid.code.expect_err("invalid explicit scope");
            assert_eq!(invalid.selections, []);
        }
        assert_eq!(request(&[], &report).selections, [None]);
    }

    fn repeatable_explicit(file: &str, identity: &str, report: &Value) {
        let second_identity = format!("{identity}_other");
        let second_file = "src/zzz_other.rs";
        let expected_same_file = format!("{identity} in {file}, {second_identity} in {file}");
        for args in [
            vec![
                "--json",
                "--function",
                file,
                identity,
                "--function",
                file,
                &second_identity,
            ],
            vec![
                "--function",
                file,
                &second_identity,
                "--json",
                "--function",
                file,
                identity,
            ],
        ] {
            let reply = request(&args, report);
            assert_eq!(reply.code.expect("reported survivor"), ExitCode::FAILURE);
            assert_eq!(reply.selections, [Some(expected_same_file.clone())]);
            assert_eq!(
                serde_json::from_str::<Value>(&reply.output).expect("JSON report"),
                *report
            );
        }
        let expected_multi_file = if file <= second_file {
            format!("{identity} in {file}, {second_identity} in {second_file}")
        } else {
            format!("{second_identity} in {second_file}, {identity} in {file}")
        };
        let multi_file = request(
            &[
                "--coverage",
                "--function",
                second_file,
                &second_identity,
                "--jobs",
                "2",
                "--function",
                file,
                identity,
            ],
            report,
        );
        assert_eq!(
            multi_file.code.expect("reported survivor"),
            ExitCode::FAILURE
        );
        assert_eq!(multi_file.selections, [Some(expected_multi_file)]);
        reject_duplicate_and_invalid_functions(
            file,
            identity,
            second_file,
            &second_identity,
            report,
        );
    }

    fn reject_duplicate_and_invalid_functions(
        file: &str,
        identity: &str,
        second_file: &str,
        second_identity: &str,
        report: &Value,
    ) {
        let duplicate_cases: [(Vec<&str>, usize); 2] = [
            (
                vec!["--function", file, identity, "--function", file, identity],
                2,
            ),
            (
                vec![
                    "--function",
                    file,
                    identity,
                    "--function",
                    second_file,
                    second_identity,
                    "--function",
                    file,
                    identity,
                ],
                3,
            ),
        ];
        for (args, expected_occurrence) in duplicate_cases {
            let duplicate = request(&args, report);
            let duplicate_err = duplicate.code.expect_err("duplicate --function rejected");
            assert!(matches!(
                duplicate_err,
                CliError::DuplicateFunction { occurrence } if occurrence == expected_occurrence
            ));
            let rendered = duplicate_err.to_string();
            let debug_rendered = format!("{duplicate_err:?}");
            assert_eq!(
                rendered,
                format!("duplicate --function selector at occurrence {expected_occurrence}")
            );
            assert!(!rendered.contains(file));
            assert!(!rendered.contains(identity));
            assert!(!debug_rendered.contains(file));
            assert!(!debug_rendered.contains(identity));
            assert_eq!(duplicate.selections, []);
        }
        for args in [
            vec!["--function", file, identity, "--function", file],
            vec![
                "--function",
                file,
                identity,
                "--function",
                "",
                second_identity,
            ],
            vec!["--function", file, identity, "--function", file, ""],
            vec![
                "--function",
                file,
                identity,
                "--function",
                "--json",
                second_identity,
            ],
            vec!["--function", file, identity, "--function", file, "--json"],
        ] {
            let invalid = request(&args, report);
            let _rejected = invalid.code.expect_err("invalid repeated --function args");
            assert_eq!(invalid.selections, []);
        }
    }

    /// A successful parent capture prints one identifier. A failed capture prints none.
    pub(super) fn parent_receipt(id: &str) {
        let receipt = Value::String(id.to_owned());
        let captured = request(&["--capture-parent"], &receipt);
        assert_eq!(captured.code.expect("parent captured"), ExitCode::SUCCESS);
        assert_eq!(captured.output, format!("{id}\n"));
        assert_eq!(
            (
                captured.capture_called,
                captured.selections,
                captured.oracle
            ),
            (true, Vec::new(), None)
        );
        let failure = request(&["--capture-parent"], &Value::Null);
        let _capture_error = failure.code.expect_err("unavailable parent receipt");
        assert_eq!(failure.output, "");
        assert_eq!(
            (failure.capture_called, failure.selections, failure.oracle),
            (true, Vec::new(), None)
        );
        for invalid in [
            ["--capture-parent", "HEAD"],
            ["--json", "--capture-parent"],
            ["--capture-parent", "--json"],
        ] {
            let rejected = request(&invalid, &receipt);
            let _usage_error = rejected
                .code
                .expect_err("conflicting parent-capture arguments");
            assert_eq!(rejected.output, "");
            assert_eq!(
                (
                    rejected.capture_called,
                    rejected.selections,
                    rejected.oracle
                ),
                (false, Vec::new(), None)
            );
        }
        let help = request(&["--help"], &Value::Null);
        assert_eq!(help.code.expect("valid help"), ExitCode::SUCCESS);
        assert!(help.output.contains("rti --capture-parent"));
        assert_eq!(
            (help.capture_called, help.selections, help.oracle),
            (false, Vec::new(), None)
        );
    }

    pub(super) fn request(args: &[&str], report: &Value) -> Response {
        use crate::driver::Request;

        let arguments: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let mut out = Vec::new();
        let mut modes = Vec::new();
        let mut selections = Vec::new();
        let mut oracle = None;
        let mut parallel = None;
        let mut capture_called = false;
        let code = invoke(
            &arguments,
            &mut out,
            |request, mode| {
                modes.push(mode);
                selections.push(match request {
                    Request::AllFunctions => Some("all-functions".to_owned()),
                    Request::Diff(reference) => reference.map(str::to_owned),
                    Request::Functions(selectors) => Some(
                        selectors
                            .iter()
                            .map(|selector| {
                                format!("{} in {}", selector.identity(), selector.file())
                            })
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                });
                report.clone()
            },
            |path: &Path, request: &super::OracleRequest| {
                oracle = Some((path.display().to_string(), request.clone()));
                Ok(())
            },
            |path: &Path| {
                parallel = Some(path.display().to_string());
                if report.is_null() {
                    Err(CliError::Io(io::Error::other(
                        "parallel coordinator failed",
                    )))
                } else if report.get("status").and_then(Value::as_str) == Some("survived") {
                    Ok(ExitCode::FAILURE)
                } else {
                    Ok(ExitCode::SUCCESS)
                }
            },
            || {
                capture_called = true;
                report
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| CliError::Io(io::Error::other("parent capture failed")))
            },
        );
        Response {
            capture_called,
            code,
            modes,
            output: String::from_utf8(out).expect("UTF-8 CLI output"),
            parallel,
            selections,
            oracle,
        }
    }

    /// Verify version flags, failing oracle callbacks, and every I/O write error propagation path in `invoke`.
    pub(super) fn invoke_error_paths(reference: &str) {
        let to_args = |slice: &[&str]| {
            slice
                .iter()
                .map(|arg| (*arg).to_owned())
                .collect::<Vec<_>>()
        };
        for version_flag in ["--version", "-V"] {
            let reply = request(&[version_flag], &Value::Null);
            assert_eq!(reply.code.expect("version"), ExitCode::SUCCESS);
            assert_eq!(reply.output, format!("rti {}\n", env!("CARGO_PKG_VERSION")));
        }

        let mut sink = Vec::new();
        let oracle_err = invoke(
            &to_args(&["__oracle", reference, "baseline", "pkg"]),
            &mut sink,
            |_, _| sample("passed"),
            |_, _| Err(CliError::Io(io::Error::other("oracle failed"))),
            |_| Ok(ExitCode::SUCCESS),
            || Ok("parent".to_owned()),
        )
        .expect_err("oracle callback error propagates");
        assert!(matches!(oracle_err, CliError::Io(_)));

        let report = sample("passed");
        let json_len = serde_json::to_vec(&report)
            .expect("serialize sample report")
            .len();
        for (args, budget) in [
            (&["--capture-parent"][..], 0),
            (&["--version"][..], 0),
            (&["--help"][..], 0),
            (&[reference][..], 0),
            (&["--json", reference][..], 0),
            (&["--json", reference][..], json_len),
        ] {
            let mut writer = FailAfterWriter { remaining: budget };
            let err = invoke(
                &to_args(args),
                &mut writer,
                |_, _| report.clone(),
                |_, _| Ok(()),
                |_| Ok(ExitCode::SUCCESS),
                || Ok("parent".to_owned()),
            )
            .expect_err("writer failure propagates");
            assert!(matches!(err, CliError::Io(_) | CliError::Json(_)));
        }
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::expect_used,
        reason = "successful fixture requests must return their expected status and JSON"
    )]
    mod invoke {
        use crate::cli::test_support::{
            explicit, invoke_error_paths, parent_receipt, request, sample,
        };
        use serde_json::Value;
        use std::process::ExitCode;

        #[test]
        fn prints_the_parent_receipt() {
            parent_receipt("0123456789abcdef");
        }

        #[test]
        fn dispatches_internal_parallel_coordinator_and_rejects_bad_arity() {
            use crate::cli::CliError;

            let passed = request(&["__parallel", "/tmp/rti-run"], &sample("passed"));
            assert_eq!(passed.code.expect("parallel pass"), ExitCode::SUCCESS);
            assert_eq!(passed.parallel.as_deref(), Some("/tmp/rti-run"));
            assert_eq!(
                (passed.capture_called, passed.selections, passed.oracle),
                (false, Vec::new(), None)
            );
            let survived = request(&["__parallel", "/tmp/rti-run"], &sample("survived"));
            assert_eq!(survived.code.expect("parallel findings"), ExitCode::FAILURE);
            assert_eq!(survived.parallel.as_deref(), Some("/tmp/rti-run"));
            let failed = request(&["__parallel", "/tmp/rti-run"], &Value::Null);
            let _io_err = failed.code.expect_err("parallel coordinator error");
            assert_eq!(failed.parallel.as_deref(), Some("/tmp/rti-run"));
            for bad in [&["__parallel"][..], &["__parallel", "/tmp/a", "extra"][..]] {
                let rejected = request(bad, &sample("passed"));
                let err = rejected.code.expect_err("bad __parallel arity rejected");
                assert!(matches!(err, CliError::ParallelArgsRequired));
                assert_eq!(err.to_string(), "__parallel requires a run directory");
                assert_eq!(rejected.parallel, None);
            }
        }

        #[test]
        fn accepts_one_exact_scope() {
            explicit("src/parser.rs", "parser::Parser::new");
        }

        #[test]
        fn reports_check_status_and_output() {
            let report = sample("survived");
            let response = request(&["--json", "HEAD"], &report);
            assert_eq!(response.code.expect("reported status"), ExitCode::FAILURE);
            assert_eq!(response.selections, [Some(String::from("HEAD"))]);
            assert_eq!(
                response
                    .output
                    .strip_suffix('\n')
                    .map(|line| serde_json::from_str::<Value>(line).expect("JSON")),
                Some(report)
            );

            let mut diagnosis = sample("incomplete");
            *diagnosis
                .pointer_mut("/mutants/0/detail")
                .expect("fixture detail") = Value::String("assertion rejected".into());
            assert!(
                request(&[], &diagnosis)
                    .output
                    .contains("m f open assertion rejected\n")
            );

            let human = request(&[], &sample("passed"));
            assert_eq!(human.code.expect("clean run"), ExitCode::SUCCESS);
            assert_eq!(human.selections, [None]);
            assert_eq!(
                human.output,
                "RTI passed for fixture (working tree abc)\ndiagnostic\ncoverage pub_fn covered (unit=true, property=true, combined=true)\ncoverage priv_fn [private] uncovered (clients=0, combined=false)\nm f open 42\nEvents: journal\n"
            );

            let mut with_skipped = sample("passed");
            let _inserted = with_skipped.as_object_mut().expect("report object").insert(
                "skipped".to_owned(),
                serde_json::json!([
                    {"path": "tests/integration/a.rs", "reason": "non-production Cargo target"}
                ]),
            );
            assert!(!request(&[], &with_skipped).output.contains("skipped "));
            assert!(
                request(&["--verbose"], &with_skipped)
                    .output
                    .contains("skipped tests/integration/a.rs (non-production Cargo target)\n")
            );

            let mut survived = sample("survived");
            let line: u64 = 12;
            let column: u64 = 9;
            let _replaced = survived.as_object_mut().expect("report object").insert(
                "mutants".to_owned(),
                serde_json::json!([{
                    "id": "m-1",
                    "file": "src/lib.rs",
                    "line": line,
                    "column": column,
                    "function": "pkg::check",
                    "original": ">",
                    "replacement": ">=",
                    "outcome": "suites",
                    "unit": "killed",
                    "property": "survived",
                    "closed": false,
                    "detail": {}
                }]),
            );
            assert!(
                request(&[], &survived)
                    .output
                    .contains("SURVIVED src/lib.rs:12:9 [property] m-1 pkg::check: > => >=\n")
            );
            assert_eq!(
                request(&[], &sample("incomplete"))
                    .code
                    .expect("incomplete"),
                ExitCode::from(2)
            );
        }

        #[test]
        fn qualifies_colliding_coverage_rows_by_file() {
            let mut colliding_cov = sample("survived");
            let _replaced_cov = colliding_cov
                .as_object_mut()
                .expect("report object")
                .insert(
                    "coverage".to_owned(),
                    serde_json::json!([
                        {
                            "file": "src/lib.rs",
                            "function": "run",
                            "visibility": "public",
                            "passed": true,
                            "combined_passed": true,
                            "unit": {"covered": true},
                            "property": {"covered": true}
                        },
                        {
                            "file": "src/main.rs",
                            "function": "run",
                            "visibility": "public",
                            "passed": false,
                            "combined_passed": false,
                            "unit": {"covered": true},
                            "property": {"covered": false}
                        },
                        {
                            "file": "src/other.rs",
                            "function": "unique_fn",
                            "visibility": "public",
                            "passed": true,
                            "combined_passed": true,
                            "unit": {"covered": true},
                            "property": {"covered": true}
                        }
                    ]),
                );
            let colliding_out = request(&[], &colliding_cov).output;
            assert!(colliding_out.contains(
                "coverage run in src/lib.rs covered (unit=true, property=true, combined=true)\n"
            ));
            assert!(colliding_out.contains(
                "coverage run in src/main.rs uncovered (unit=true, property=false, combined=false)\n"
            ));
            assert!(colliding_out.contains(
                "coverage unique_fn covered (unit=true, property=true, combined=true)\n"
            ));
        }

        #[test]
        fn qualifies_single_fail_fast_coverage_row_using_full_scope() {
            let mut fail_fast = sample("survived");
            let obj = fail_fast.as_object_mut().expect("report object");
            let _inserted_scope = obj.insert(
                "scope".to_owned(),
                serde_json::json!([
                    {"file": "src/lib.rs", "function": "run"},
                    {"file": "src/main.rs", "function": "run"}
                ]),
            );
            let _replaced_cov = obj.insert(
                "coverage".to_owned(),
                serde_json::json!([
                    {
                        "file": "src/lib.rs",
                        "function": "run",
                        "visibility": "public",
                        "passed": false,
                        "combined_passed": false,
                        "unit": {"covered": true},
                        "property": {"covered": false}
                    }
                ]),
            );
            let output = request(&[], &fail_fast).output;
            assert!(output.contains(
                "coverage run in src/lib.rs uncovered (unit=true, property=false, combined=false)\n"
            ));
            assert!(!output.contains("coverage run uncovered"));
        }

        #[test]
        fn resolves_coverage_and_mutate_flag_matrix() {
            use super::super::parse_run_args;
            use crate::driver::ExecutionMode;
            use core::num::NonZeroUsize;
            let parse = |args: &[&str]| {
                let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
                parse_run_args(&owned).expect("valid CLI flags").mode
            };
            let cov_and_mut = ExecutionMode::Coverage {
                fail_fast: false,
                jobs: None,
                then_mutate: true,
            };
            let cov_only = ExecutionMode::Coverage {
                fail_fast: false,
                jobs: None,
                then_mutate: false,
            };
            let fast = ExecutionMode::FastTests {
                fail_fast: false,
                jobs: None,
            };
            assert_eq!(parse(&[]), cov_and_mut);
            assert_eq!(parse(&["--coverage"]), cov_only);
            assert_eq!(parse(&["--no-mutate"]), cov_only);
            assert_eq!(parse(&["--coverage", "--no-mutate"]), cov_only);
            let mutate_only = ExecutionMode::MutationOnly { jobs: None };
            assert_eq!(parse(&["--mutate"]), mutate_only);
            assert_eq!(parse(&["--no-coverage"]), mutate_only);
            assert_eq!(parse(&["--no-coverage", "--mutate"]), mutate_only);
            assert_eq!(parse(&["--coverage", "--mutate"]), cov_and_mut);
            assert_eq!(parse(&["--no-coverage", "--no-mutate"]), fast);
            assert_eq!(parse(&["--fast"]), fast);

            let three = NonZeroUsize::new(3);
            let passed = sample("passed");
            for (args, expected) in [
                (
                    &["--jobs", "3", "--fail-fast"][..],
                    ExecutionMode::Coverage {
                        fail_fast: true,
                        jobs: three,
                        then_mutate: true,
                    },
                ),
                (
                    &["--fast", "--jobs", "3", "--fail-fast"][..],
                    ExecutionMode::FastTests {
                        fail_fast: true,
                        jobs: three,
                    },
                ),
                (
                    &["--mutate", "--jobs", "3"][..],
                    ExecutionMode::MutationOnly { jobs: three },
                ),
            ] {
                assert_eq!(parse(args), expected);
                let invoked = request(args, &passed);
                assert_eq!(
                    invoked.code.expect("valid CLI invocation"),
                    ExitCode::SUCCESS
                );
                assert_eq!(invoked.modes, vec![expected]);
            }

            for invalid in [
                &["--fast", "--fast"][..],
                &["--fast", "--coverage"][..],
                &["--coverage", "--fast"][..],
                &["--fast", "--mutate"][..],
                &["--mutate", "--fast"][..],
                &["--fast", "--no-coverage"][..],
                &["--no-coverage", "--fast"][..],
                &["--fast", "--no-mutate"][..],
                &["--no-mutate", "--fast"][..],
                &["--fast", "--coverage", "--mutate"][..],
            ] {
                let owned: Vec<String> = invalid.iter().map(|arg| (*arg).to_owned()).collect();
                let _err = parse_run_args(&owned).expect_err("conflicting --fast rejected");
            }

            let unit_count: u64 = 2;
            let prop_count: u64 = 1;
            let total_count: u64 = 3;
            let mut failed_tests = sample("failed");
            let _inserted = failed_tests.as_object_mut().expect("report object").insert(
                "tests".to_owned(),
                serde_json::json!({
                    "passed": false,
                    "unit_tests": unit_count,
                    "property_tests": prop_count,
                    "missing": ["missing property tests for pkg::f"],
                    "failures": [{"package": "pkg", "target": "pkg", "tests": total_count, "output": "boom"}],
                }),
            );
            let reply = request(&["--no-coverage", "--no-mutate"], &failed_tests);
            assert_eq!(reply.code.expect("failed test status"), ExitCode::FAILURE);
            assert!(reply.output.contains("tests failed (2 unit, 1 property)\n"));
            assert!(reply.output.contains("missing property tests for pkg::f\n"));
            assert!(reply.output.contains("FAILED pkg/pkg: boom\n"));
        }

        #[test]
        fn distinguishes_help_oracles_and_invalid_arguments() {
            for args in [["--help"], ["-h"]] {
                let reply = request(&args, &Value::Null);
                assert_eq!(reply.code.expect("help"), ExitCode::SUCCESS);
                assert!(reply.output.starts_with("Usage: rti "));
                assert!(reply.output.contains(
                    "--function FILE QUALIFIED_NAME [--function FILE QUALIFIED_NAME ...]"
                ));
                assert_eq!(reply.selections, []);
            }
            for args in [["--version"], ["-V"]] {
                let reply = request(&args, &Value::Null);
                assert_eq!(reply.code.expect("version"), ExitCode::SUCCESS);
                assert_eq!(reply.output, format!("rti {}\n", env!("CARGO_PKG_VERSION")));
                assert_eq!(reply.selections, []);
            }
            let reply = request(&["__oracle", "here", "mutant", "m1"], &Value::Null);
            assert_eq!(reply.code.expect("oracle success"), ExitCode::SUCCESS);
            assert_eq!(
                reply.oracle,
                Some((
                    "here".into(),
                    super::super::OracleRequest::parse("mutant", "m1").expect("valid request"),
                ))
            );
            let bad_oracle = request(&["__oracle", "here", "unknown", "m1"], &Value::Null);
            assert!(matches!(
                bad_oracle.code.expect_err("unknown oracle phase rejected"),
                super::super::CliError::Execution(_)
            ));
            assert_eq!(
                (bad_oracle.selections, bad_oracle.oracle),
                (Vec::new(), None)
            );
            for args in [
                vec!["__oracle"],
                vec!["__oracle", "here", "mutant"],
                vec!["__oracle", "here", "mutant", "m1", "extra"],
                vec!["--json", "--json"],
                vec!["HEAD", "HEAD^"],
                vec!["--bad"],
                vec![""],
                vec!["other", "here", "mutant", "m1"],
            ] {
                let invalid = request(&args, &Value::Null);
                let _why = invalid.code.expect_err("invalid arguments");
                assert_eq!((invalid.selections, invalid.oracle), (Vec::new(), None));
            }
            invoke_error_paths("HEAD");
        }
    }

    mod invocation {
        mod termination {
            mod report {
                use crate::cli::{CliError, Invocation};
                use rust_test_isolator::format_error_chain;
                use std::process::{ExitCode, Termination as _};

                #[test]
                fn forwards_nonzero_and_reports_errors() {
                    use core::num::IntErrorKind;

                    assert_eq!(
                        Invocation(Ok(ExitCode::from(101))).report(),
                        ExitCode::from(101)
                    );
                    assert_eq!(Invocation(Err(CliError::Usage)).report(), ExitCode::from(2));
                    let bad_jobs =
                        super::super::super::super::parse_jobs("0").expect_err("zero jobs fails");
                    assert!(matches!(
                        &bad_jobs,
                        CliError::InvalidJobsValue { source } if *source.kind() == IntErrorKind::Zero
                    ));
                    assert_eq!(bad_jobs.to_string(), "expected positive integer for --jobs");
                    let chain = format_error_chain(&bad_jobs);
                    assert_eq!(
                        chain,
                        "expected positive integer for --jobs: number would be zero for non-zero type"
                    );
                }
            }
        }
    }

    mod repeated_flag {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::cli::{CliError, RepeatedFlag};

                    #[test]
                    fn renders_exact_cli_flag_spelling_for_each_variant() {
                        let expected = [
                            (RepeatedFlag::FailFast, "--fail-fast"),
                            (RepeatedFlag::Jobs, "--jobs"),
                            (RepeatedFlag::Json, "--json"),
                            (RepeatedFlag::Verbose, "--verbose"),
                        ];
                        for (flag, spelling) in expected {
                            assert_eq!(flag.to_string(), spelling);
                            assert_eq!(
                                CliError::DuplicateFlag { flag }.to_string(),
                                format!("duplicate {spelling}")
                            );
                        }
                    }
                }
            }
        }
    }

    mod toggle_conflict {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::cli::{CliError, ToggleConflict};

                    #[test]
                    fn renders_exact_toggle_conflict_group_for_each_variant() {
                        let expected = [
                            (ToggleConflict::Coverage, "--coverage / --no-coverage"),
                            (
                                ToggleConflict::FastCoverage,
                                "--fast / --coverage / --no-coverage",
                            ),
                            (
                                ToggleConflict::FastMutate,
                                "--fast / --mutate / --no-mutate",
                            ),
                            (ToggleConflict::Mutate, "--mutate / --no-mutate"),
                        ];
                        for (conflict, spelling) in expected {
                            assert_eq!(conflict.to_string(), spelling);
                            assert_eq!(
                                CliError::ConflictingToggle { conflict }.to_string(),
                                format!("duplicate or conflicting {spelling}")
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    #![expect(
        clippy::expect_used,
        reason = "valid generated requests must report their status and JSON"
    )]
    mod invoke {
        use crate::cli::CliError;
        use crate::cli::test_support::{
            cases, explicit, invoke_error_paths, parent_receipt, request, sample,
        };
        use crate::driver::ExecutionMode;
        use core::num::NonZeroUsize;
        use proptest::prelude::*;
        use serde_json::Value;
        use std::process::ExitCode;

        proptest! {
            #![proptest_config(cases())]
            #[test]
            fn prints_only_the_supplied_parent_receipt(id in "[a-f0-9]{40}") {
                parent_receipt(&id);
            }
            #[test]
            fn routes_a_generated_function(file in "src/[a-z]{1,6}\\.rs",identity in "module::[a-z]{1,7}") {
                explicit(&file,&identity);
            }
            #[test]
            fn preserves_agent_commands(reference in "[a-zA-Z0-9]{1,10}", flag_first in any::<bool>()) {
                for (status,code) in [("passed",ExitCode::SUCCESS),("survived",ExitCode::FAILURE),("superseded",ExitCode::from(2))] {
                    let expected=sample(status);
                    let args=if flag_first {["--json",&reference]} else {[&reference,"--json"]};
                    let reply=request(&args,&expected);
                    prop_assert_eq!(reply.code.expect("status"),code);
                    prop_assert_eq!(reply.selections,[Some(reference.clone())]);
                    prop_assert_eq!(serde_json::from_str::<Value>(&reply.output).expect("JSON"),expected);
                    let mut message=sample(status);
                    *message.pointer_mut("/mutants/0/detail").expect("fixture detail")=Value::String(reference.clone());
                    let expected_line=format!("m f open {reference}");
                    prop_assert!(request(&[&reference],&message).output.lines().any(|line| line==expected_line));
                    let human=request(&[&reference],&sample(status));
                    prop_assert!(human.output.contains("diagnostic\n"));
                    prop_assert!(human.output.contains("coverage pub_fn covered (unit=true, property=true, combined=true)\n"));
                    prop_assert!(human.output.contains("coverage priv_fn [private] uncovered (clients=0, combined=false)\n"));
                    prop_assert!(human.output.contains("open 42\n"));
                    prop_assert!(human.output.ends_with("Events: journal\n"));
                }
                let mut colliding = sample("survived");
                let obj = colliding.as_object_mut().expect("report object");
                let _inserted_scope = obj.insert(
                    "scope".to_owned(),
                    serde_json::json!([
                        {"file": "src/lib.rs", "function": reference},
                        {"file": "src/main.rs", "function": reference},
                        {"file": "src/other.rs", "function": "unique_fn"}
                    ]),
                );
                let _inserted_cov = obj.insert(
                    "coverage".to_owned(),
                    serde_json::json!([
                        {
                            "file": "src/lib.rs",
                            "function": reference,
                            "visibility": "public",
                            "passed": false,
                            "combined_passed": false,
                            "unit": {"covered": true},
                            "property": {"covered": false}
                        },
                        {
                            "file": "src/other.rs",
                            "function": "unique_fn",
                            "visibility": "public",
                            "passed": true,
                            "combined_passed": true,
                            "unit": {"covered": true},
                            "property": {"covered": true}
                        }
                    ]),
                );
                let colliding_out = request(&[], &colliding).output;
                let lib_line = format!("coverage {reference} in src/lib.rs uncovered (unit=true, property=false, combined=false)\n");
                prop_assert!(colliding_out.contains(&lib_line));
                prop_assert!(colliding_out.contains("coverage unique_fn covered (unit=true, property=true, combined=true)\n"));
                let help=request(&["-h"],&Value::Null);
                prop_assert_eq!(help.selections,Vec::<Option<String>>::new());
                prop_assert!(help.output.contains("Usage: rti "));
                let callback=request(&["__oracle",&reference,"baseline","package"],&Value::Null);
                let short_oracle = matches!(
                    request(&["__oracle", &reference], &Value::Null).code,
                    Err(CliError::OracleArgsRequired)
                );
                prop_assert!(short_oracle);
                let bad_oracle = request(&["__oracle", &reference, "unknown", "m1"], &Value::Null);
                let rejected_phase = matches!(bad_oracle.code, Err(CliError::Execution(_)));
                prop_assert!(rejected_phase);
                prop_assert_eq!(bad_oracle.oracle, None);
                prop_assert_eq!(
                    callback.oracle,
                    Some((
                        reference.clone(),
                        super::super::OracleRequest::parse("baseline", "package")
                            .expect("valid request"),
                    ))
                );
                for args in [vec![reference.as_str(),"x","y","z"],vec!["--json","--json"],vec!["--bogus"],vec![""]] {
                    let invalid=request(&args,&Value::Null);
                    prop_assert!(invalid.code.is_err());
                    prop_assert_eq!((invalid.selections,invalid.oracle),(Vec::new(),None));
                }
                invoke_error_paths(&reference);
            }

            #[test]
            fn routes_generated_execution_modes(
                jobs in NonZeroUsize::MIN.get()..=8,
                fail_fast in any::<bool>(),
            ) {
                let expected_jobs = NonZeroUsize::new(jobs);
                let jobs_text = jobs.to_string();
                let passed = sample("passed");
                for (flags, supports_fail_fast, expected) in [
                    (
                        vec!["--jobs", jobs_text.as_str()],
                        true,
                        ExecutionMode::Coverage {
                            fail_fast,
                            jobs: expected_jobs,
                            then_mutate: true,
                        },
                    ),
                    (
                        vec!["--coverage", "--jobs", jobs_text.as_str()],
                        true,
                        ExecutionMode::Coverage {
                            fail_fast,
                            jobs: expected_jobs,
                            then_mutate: false,
                        },
                    ),
                    (
                        vec!["--mutate", "--jobs", jobs_text.as_str()],
                        false,
                        ExecutionMode::MutationOnly {
                            jobs: expected_jobs,
                        },
                    ),
                    (
                        vec!["--fast", "--jobs", jobs_text.as_str()],
                        true,
                        ExecutionMode::FastTests {
                            fail_fast,
                            jobs: expected_jobs,
                        },
                    ),
                ] {
                    let mut args = flags;
                    if fail_fast && supports_fail_fast {
                        args.push("--fail-fast");
                    }
                    let response = request(&args, &passed);
                    prop_assert_eq!(response.code.expect("valid CLI flags"), ExitCode::SUCCESS);
                    prop_assert_eq!(response.modes, vec![expected]);
                }
            }

            #[test]
            fn dispatches_parallel_directory_and_rejects_bad_arity(
                dir in "/[a-z0-9_-]{1,12}(/[a-z0-9_-]{1,12}){0,2}",
                extra in "[a-z0-9_-]{1,10}",
                survived in any::<bool>(),
            ) {
                use crate::cli::CliError;

                let report = sample(if survived { "survived" } else { "passed" });
                let ok = request(&["__parallel", &dir], &report);
                prop_assert_eq!(
                    ok.code.expect("valid __parallel dispatch"),
                    if survived { ExitCode::FAILURE } else { ExitCode::SUCCESS }
                );
                prop_assert_eq!(ok.parallel.as_deref(), Some(dir.as_str()));
                prop_assert!(ok.selections.is_empty());
                prop_assert!(ok.oracle.is_none());
                let bad_extra = request(&["__parallel", &dir, &extra], &report);
                let err = bad_extra.code.expect_err("extra __parallel arg rejected");
                prop_assert!(matches!(err, CliError::ParallelArgsRequired));
                prop_assert_eq!(err.to_string(), "__parallel requires a run directory");
                prop_assert!(bad_extra.parallel.is_none());
            }
        }
    }

    mod invocation {
        mod termination {
            mod report {
                use crate::cli::{Invocation, test_support::cases};
                use proptest::prelude::*;
                use std::process::{ExitCode, Termination as _};
                proptest! {
                #![proptest_config(cases())]
                        #[test]
                        fn preserves_status(status in 0..=u8::MAX) {
                            prop_assert_eq!(Invocation(Ok(ExitCode::from(status))).report(),ExitCode::from(status));
                        }
                    }
            }
        }
    }

    mod repeated_flag {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::cli::{CliError, RepeatedFlag, test_support::cases};
                    use proptest::prelude::*;

                    proptest! {
                        #![proptest_config(cases())]
                        #[test]
                        fn matches_expected_flag_spelling_and_duplicate_error(
                            context in "[a-z]{1,8}",
                        ) {
                            let expected_flags = [
                                (RepeatedFlag::FailFast, "--fail-fast"),
                                (RepeatedFlag::Jobs, "--jobs"),
                                (RepeatedFlag::Json, "--json"),
                                (RepeatedFlag::Verbose, "--verbose"),
                            ];
                            for (flag, expected) in expected_flags {
                                prop_assert_eq!(flag.to_string(), expected);
                                prop_assert_eq!(
                                    format!("{context}:{flag}"),
                                    format!("{context}:{expected}")
                                );
                                prop_assert_eq!(
                                    CliError::DuplicateFlag { flag }.to_string(),
                                    format!("duplicate {expected}")
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod toggle_conflict {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::cli::{CliError, ToggleConflict, test_support::cases};
                    use proptest::prelude::*;

                    proptest! {
                        #![proptest_config(cases())]
                        #[test]
                        fn matches_expected_group_spelling_and_conflict_error(
                            context in "[a-z]{1,8}",
                        ) {
                            let expected_conflicts = [
                                (ToggleConflict::Coverage, "--coverage / --no-coverage"),
                                (
                                    ToggleConflict::FastCoverage,
                                    "--fast / --coverage / --no-coverage",
                                ),
                                (
                                    ToggleConflict::FastMutate,
                                    "--fast / --mutate / --no-mutate",
                                ),
                                (ToggleConflict::Mutate, "--mutate / --no-mutate"),
                            ];
                            for (conflict, expected) in expected_conflicts {
                                prop_assert_eq!(conflict.to_string(), expected);
                                prop_assert_eq!(
                                    format!("{context}:{conflict}"),
                                    format!("{context}:{expected}")
                                );
                                prop_assert_eq!(
                                    CliError::ConflictingToggle { conflict }.to_string(),
                                    format!("duplicate or conflicting {expected}")
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
