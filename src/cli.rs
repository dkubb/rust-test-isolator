//! Translate command-line requests and reports at the process boundary.

extern crate alloc;

use alloc::collections::BTreeMap;
use core::fmt;
use core::num::{NonZeroUsize, ParseIntError};
use core::slice::Iter;
use rust_test_isolator::checkout::CheckoutError;
use rust_test_isolator::driver::{
    CoverageDetail, CoverageRow, MutantReport, RunEvidence, RunReport, ScopeEntry,
};
use rust_test_isolator::execution::{ExecutionError, OracleRequest};
use rust_test_isolator::nominal::NominalError;
use rust_test_isolator::{CheckEvidence, PropertyOutcome, Status, UnitOutcome, format_error_chain};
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
    run: impl FnOnce(super::driver::Request<'_>, super::driver::ExecutionMode) -> RunReport,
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
            let wire = serde_json::to_value(&report)?;
            serde_json::to_writer(&mut *out, &wire)?;
            writeln!(out)?;
        }
        OutputMode::Human { verbose } => write_summary(out, &report, verbose)?,
    }
    Ok(match report.outcome.status() {
        Status::Passed => ExitCode::SUCCESS,
        Status::Survived | Status::Failed => ExitCode::FAILURE,
        Status::Incomplete | Status::Superseded => ExitCode::from(2),
    })
}

/// Format one mutant report row, highlighting surviving mutants with file, line, column, suites, and diff.
fn write_mutant_row(out: &mut impl io::Write, row: &MutantReport) -> io::Result<()> {
    let survived_suites = match row.evidence {
        CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Survived) => {
            Some("unit/property")
        }
        CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Killed) => Some("unit"),
        CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived) => Some("property"),
        CheckEvidence::Open => Some(row.outcome()),
        CheckEvidence::EquivalentByLint
        | CheckEvidence::Proof
        | CheckEvidence::Structure
        | CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed) => None,
    };
    if let Some(suites) = survived_suites {
        let file = row.file.as_inner();
        let location = row.location.map_or_else(
            || file.to_owned(),
            |loc| format!("{file}:{}:{}", loc.line, loc.column),
        );
        return writeln!(
            out,
            "SURVIVED {location} [{suites}] {} {}: {} => {}",
            row.id, row.function, row.original, row.replacement,
        );
    }
    write!(out, "{} {} {} ", row.id, row.function, row.outcome())?;
    if let Some(message) = row.detail.as_str() {
        writeln!(out, "{message}")
    } else {
        writeln!(out, "{}", row.detail)
    }
}

/// Count how many entries share each function identity across `scope`, falling back to `rows`.
fn coverage_function_counts<'report>(
    rows: &'report [CoverageRow],
    scope: &'report [ScopeEntry],
) -> BTreeMap<&'report str, usize> {
    let mut counts: BTreeMap<&'report str, usize> = BTreeMap::new();
    if scope.is_empty() {
        for row in rows {
            let count = counts.entry(row.function.as_inner().as_str()).or_insert(0);
            *count = count.wrapping_add(1);
        }
    } else {
        for entry in scope {
            let count = counts
                .entry(entry.function.as_inner().as_str())
                .or_insert(0);
            *count = count.wrapping_add(1);
        }
    }
    counts
}

/// Format human-readable coverage summary rows, qualifying colliding function names by file path.
fn write_coverage_rows(
    out: &mut impl io::Write,
    rows: &[CoverageRow],
    scope: &[ScopeEntry],
) -> io::Result<()> {
    let counts = coverage_function_counts(rows, scope);
    for row in rows {
        let status = if row.passed() { "covered" } else { "uncovered" };
        let function = row.function.as_inner().as_str();
        let collides = counts.get(function).copied().unwrap_or(0) > 1;
        let label = if collides {
            format!("{function} in {}", row.file)
        } else {
            function.to_owned()
        };
        let combined_ok = row.combined_passed();
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow CoverageDetail fields cleanly without ref patterns"
        )]
        match &row.detail {
            CoverageDetail::Private { clients } => {
                let covering = clients.covering_count();
                writeln!(
                    out,
                    "coverage {label} [private] {status} (clients={covering}, combined={combined_ok})",
                )?;
            }
            CoverageDetail::Public {
                combined: _combined,
                property,
                unit,
            } => {
                let unit_ok = unit.is_covered();
                let prop_ok = property.is_covered();
                writeln!(
                    out,
                    "coverage {label} {status} (unit={unit_ok}, property={prop_ok}, combined={combined_ok})",
                )?;
            }
        }
    }
    Ok(())
}

/// Show the caller the selected source, survivors, and full event log.
fn write_summary(out: &mut impl io::Write, report: &RunReport, verbose: bool) -> io::Result<()> {
    let tree = report
        .working_tree
        .as_ref()
        .map_or("unknown", |id| id.as_inner().as_str());
    writeln!(
        out,
        "RTI {} for {} (working tree {tree})",
        report.outcome.status(),
        report.selection,
    )?;
    if let Some(message) = report.outcome.error() {
        writeln!(out, "{message}")?;
    }
    if let Some(evidence) = report.outcome.evidence() {
        if verbose {
            for row in &evidence.skipped {
                writeln!(out, "skipped {} ({})", row.path.display(), row.reason)?;
            }
        }
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow RunEvidence payload cleanly without ref patterns"
        )]
        match &evidence.detail {
            RunEvidence::FastTests(tests) => {
                writeln!(
                    out,
                    "tests {} ({} unit, {} property)",
                    if tests.passed() { "passed" } else { "failed" },
                    tests.unit_tests,
                    tests.property_tests,
                )?;
                for item in &tests.missing {
                    writeln!(out, "  {item}")?;
                }
                for failure in &tests.failures {
                    writeln!(
                        out,
                        "  FAILED {}/{}: {}",
                        failure.package, failure.target, failure.output,
                    )?;
                }
            }
            RunEvidence::Verification(verification) => {
                if let Some(rows) = verification.coverage.as_deref() {
                    write_coverage_rows(out, rows, &report.scope)?;
                }
                for row in &verification.zero_mutant_functions {
                    writeln!(
                        out,
                        "zero-mutants {} ({}): {}",
                        row.function, row.file, row.reason,
                    )?;
                }
                for row in &verification.mutants {
                    write_mutant_row(out, row)?;
                }
            }
        }
    }
    if let Some(path) = report.events.as_deref() {
        writeln!(out, "Events: {}", path.display())?;
    }
    Ok(())
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "these fixtures must produce valid UTF-8 and valid typed report fixtures"
    )]
    #![expect(
        clippy::field_scoped_visibility_modifiers,
        reason = "only the sibling suites inspect these observations"
    )]
    use super::{CliError, invoke};
    use crate::driver::{
        AxisCoverage, CombinedCoverage, CoverageDetail, CoverageRow, ExecutionMode, FunctionHit,
        LineSpan, Metrics, MutantReport, PrivateClientCoverage, PrivateClients, RetainedEvidence,
        RunEvidence, RunOutcome, RunReport, ScopeEntry, SuiteCoverage, TestBatchFailure,
        TestsReport, VerificationEvidence,
    };
    use proptest::test_runner::{Config, FileFailurePersistence};
    use rust_test_isolator::checkout::GitTreeId;
    use rust_test_isolator::mutation::MutantId;
    use rust_test_isolator::selection::{ClientPrefixes, FunctionIdentity, TestName};
    use rust_test_isolator::workspace::{PackageName, SourcePath, TargetName};
    use rust_test_isolator::{CheckEvidence, NonBlankText, Status};
    use serde_json::{Value, json};
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;

    pub(super) const SAMPLE_TREE: &str = "0123456789abcdef0123456789abcdef01234567";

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

    pub(super) fn complete_metrics() -> Metrics {
        Metrics {
            branches: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
            function: FunctionHit::Hit,
            lines: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
            regions: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
        }
    }

    pub(super) fn public_coverage_row(
        file: &str,
        function: &str,
        unit_ok: bool,
        prop_ok: bool,
        comb_ok: bool,
    ) -> CoverageRow {
        let suite = |covered, suite_mod: &str| {
            if covered {
                let test_name =
                    if function.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_') {
                        format!("{suite_mod}::{function}::case")
                    } else {
                        format!("{suite_mod}::fn_{function}::case")
                    };
                SuiteCoverage::Measured {
                    metrics: complete_metrics(),
                    tests_run: vec![TestName::try_new(test_name).expect("valid test name")],
                }
            } else {
                SuiteCoverage::NoMatchingTests
            }
        };
        CoverageRow {
            detail: CoverageDetail::Public {
                combined: if comb_ok {
                    CombinedCoverage::Measured(complete_metrics())
                } else {
                    CombinedCoverage::NoMatchingTests
                },
                property: suite(prop_ok, "proptests"),
                unit: suite(unit_ok, "tests"),
            },
            file: SourcePath::try_new(file.to_owned()).expect("valid file"),
            function: FunctionIdentity::try_new(function.to_owned()).expect("valid function"),
            package: PackageName::try_new("pkg".to_owned()).expect("valid package"),
            span_lines: LineSpan::try_new(1, 3).expect("valid span"),
            target: TargetName::try_new("pkg".to_owned()).expect("valid target"),
        }
    }

    pub(super) fn scope_entry(file: &str, function: &str) -> ScopeEntry {
        ScopeEntry {
            file: SourcePath::try_new(file.to_owned()).expect("valid file"),
            function: FunctionIdentity::try_new(function.to_owned()).expect("valid function"),
            name: function.to_owned(),
            package: PackageName::try_new("pkg".to_owned()).expect("valid package"),
            property_prefixes: Vec::new(),
            target: TargetName::try_new("pkg".to_owned()).expect("valid target"),
            unit_prefixes: Vec::new(),
        }
    }

    pub(super) fn non_blank(text: &str) -> NonBlankText {
        NonBlankText::try_new(text.to_owned()).expect("non-blank diagnostic")
    }

    pub(super) fn sample_verification(priv_covered: bool) -> VerificationEvidence {
        let pub_prefixes =
            ClientPrefixes::from_contract::<&str, _>(&[], &["pub_fn"]).expect("valid prefixes");
        let mut priv_clients = PrivateClients::new();
        if priv_covered {
            priv_clients
                .try_insert(
                    pub_prefixes,
                    PrivateClientCoverage {
                        combined_covered: true,
                        property_covered: true,
                        unit_covered: true,
                    },
                )
                .expect("unique private client");
        }
        VerificationEvidence {
            coverage: Some(vec![
                public_coverage_row("src/lib.rs", "pub_fn", true, true, true),
                CoverageRow {
                    detail: CoverageDetail::Private {
                        clients: priv_clients,
                    },
                    file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                    function: FunctionIdentity::try_new("priv_fn".to_owned()).expect("valid fn"),
                    package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                    span_lines: LineSpan::try_new(4, 6).expect("valid span"),
                    target: TargetName::try_new("pkg".to_owned()).expect("valid target"),
                },
            ]),
            mutants: vec![MutantReport {
                detail: json!({"proof": 42}),
                evidence: CheckEvidence::Proof,
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                function: FunctionIdentity::try_new("f".to_owned()).expect("valid fn"),
                id: MutantId::try_new("m".to_owned()).expect("valid id"),
                location: None,
                original: ">".to_owned(),
                replacement: ">=".to_owned(),
            }],
            zero_mutant_functions: Vec::new(),
        }
    }

    pub(super) fn sample_verification_evidence(priv_covered: bool) -> RetainedEvidence {
        RetainedEvidence {
            detail: RunEvidence::Verification(sample_verification(priv_covered)),
            foundation_checks: Vec::new(),
            skipped: Vec::new(),
        }
    }

    pub(super) fn sample(status: Status) -> RunReport {
        let outcome = match status {
            Status::Passed => {
                RunOutcome::completed(sample_verification_evidence(true)).expect("passed")
            }
            Status::Survived => {
                RunOutcome::completed(sample_verification_evidence(false)).expect("survived")
            }
            Status::Failed => RunOutcome::completed(RetainedEvidence {
                detail: RunEvidence::FastTests(TestsReport {
                    failures: vec![TestBatchFailure {
                        incomplete_tests: None,
                        output: "boom".to_owned(),
                        package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                        target: "pkg".to_owned(),
                        tests: 1,
                    }],
                    missing: Vec::new(),
                    property_tests: 1,
                    unit_tests: 1,
                }),
                foundation_checks: Vec::new(),
                skipped: Vec::new(),
            })
            .expect("failed"),
            Status::Incomplete => RunOutcome::incomplete(
                Some(non_blank("diagnostic")),
                sample_verification_evidence(false),
            )
            .expect("incomplete"),
            Status::Superseded => RunOutcome::superseded(non_blank("diagnostic")),
        };
        RunReport {
            events: Some(PathBuf::from("journal")),
            outcome,
            scope: Vec::new(),
            scope_request: None,
            selection: "fixture".to_owned(),
            working_tree: Some(GitTreeId::try_new(SAMPLE_TREE.to_owned()).expect("valid tree")),
        }
    }

    pub(super) fn fast_sample(tests: TestsReport) -> RunReport {
        RunReport {
            events: Some(PathBuf::from("journal")),
            outcome: RunOutcome::completed(RetainedEvidence {
                detail: RunEvidence::FastTests(tests),
                foundation_checks: Vec::new(),
                skipped: Vec::new(),
            })
            .expect("valid fast outcome"),
            scope: Vec::new(),
            scope_request: None,
            selection: "fixture".to_owned(),
            working_tree: Some(GitTreeId::try_new(SAMPLE_TREE.to_owned()).expect("valid tree")),
        }
    }

    pub(super) fn explicit(file: &str, identity: &str) {
        let report = sample(Status::Survived);
        let expected_json = serde_json::to_value(&report).expect("serialize report");
        for args in [
            vec!["--json", "--function", file, identity],
            vec!["--function", file, identity, "--json"],
        ] {
            let reply = request(&args, &report);
            assert_eq!(reply.code.expect("reported survivor"), ExitCode::FAILURE);
            assert_eq!(reply.selections, [Some(format!("{identity} in {file}"))]);
            assert_eq!(
                serde_json::from_str::<Value>(&reply.output).expect("JSON report"),
                expected_json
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

    fn repeatable_explicit(file: &str, identity: &str, report: &RunReport) {
        let second_identity = format!("{identity}_other");
        let second_file = "src/zzz_other.rs";
        let expected_same_file = format!("{identity} in {file}, {second_identity} in {file}");
        let expected_json = serde_json::to_value(report).expect("serialize report");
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
                expected_json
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
        report: &RunReport,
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
        let captured = request_with(&["--capture-parent"], None, Some(id));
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
        let failure = request_with(&["--capture-parent"], None, None);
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
            let rejected = request_with(&invalid, None, Some(id));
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
        let help = request_with(&["--help"], None, None);
        assert_eq!(help.code.expect("valid help"), ExitCode::SUCCESS);
        assert!(help.output.contains("rti --capture-parent"));
        assert_eq!(
            (help.capture_called, help.selections, help.oracle),
            (false, Vec::new(), None)
        );
    }

    pub(super) fn request(args: &[&str], report: &RunReport) -> Response {
        request_with(args, Some(report), None)
    }

    pub(super) fn request_with(
        args: &[&str],
        report: Option<&RunReport>,
        capture_id: Option<&str>,
    ) -> Response {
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
                report
                    .cloned()
                    .unwrap_or_else(|| sample(Status::Incomplete))
            },
            |path: &Path, request: &super::OracleRequest| {
                oracle = Some((path.display().to_string(), request.clone()));
                Ok(())
            },
            |path: &Path| {
                parallel = Some(path.display().to_string());
                let Some(rep) = report else {
                    return Err(CliError::Io(io::Error::other(
                        "parallel coordinator failed",
                    )));
                };
                if rep.outcome.status() == Status::Survived {
                    Ok(ExitCode::FAILURE)
                } else {
                    Ok(ExitCode::SUCCESS)
                }
            },
            || {
                capture_called = true;
                capture_id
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
            let reply = request_with(&[version_flag], None, None);
            assert_eq!(reply.code.expect("version"), ExitCode::SUCCESS);
            assert_eq!(reply.output, format!("rti {}\n", env!("CARGO_PKG_VERSION")));
        }

        let mut sink = Vec::new();
        let oracle_err = invoke(
            &to_args(&["__oracle", reference, "baseline", "pkg"]),
            &mut sink,
            |_, _| sample(Status::Passed),
            |_, _| Err(CliError::Io(io::Error::other("oracle failed"))),
            |_| Ok(ExitCode::SUCCESS),
            || Ok("parent".to_owned()),
        )
        .expect_err("oracle callback error propagates");
        assert!(matches!(oracle_err, CliError::Io(_)));

        let report = sample(Status::Passed);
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

        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;

            let mut non_utf8 = sample(Status::Passed);
            non_utf8.events = Some(PathBuf::from(OsString::from_vec(vec![0xff])));
            let mut non_utf8_sink = Vec::new();
            let err = invoke(
                &to_args(&["--json", reference]),
                &mut non_utf8_sink,
                |_, _| non_utf8,
                |_, _| Ok(()),
                |_| Ok(ExitCode::SUCCESS),
                || Ok("parent".to_owned()),
            )
            .expect_err("non-UTF-8 path fails serialization before writing");
            assert!(matches!(err, CliError::Json(_)));
            assert_eq!(non_utf8_sink, Vec::<u8>::new());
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
            SAMPLE_TREE, explicit, fast_sample, invoke_error_paths, non_blank, parent_receipt,
            public_coverage_row, request, request_with, sample, sample_verification,
            sample_verification_evidence, scope_entry,
        };
        use crate::driver::{
            MutantReport, RetainedEvidence, RunEvidence, RunOutcome, ScopeRequest, SkipReason,
            SkippedFile, SourceLocation, TestBatchFailure, TestsReport, ZeroMutantFunction,
        };
        use core::num::NonZeroUsize;
        use rust_test_isolator::mutation::MutantId;
        use rust_test_isolator::selection::FunctionIdentity;
        use rust_test_isolator::workspace::{NonProductionReason, PackageName, SourcePath};
        use rust_test_isolator::{CheckEvidence, PropertyOutcome, Status, UnitOutcome};
        use serde_json::{Value, json};
        use std::path::PathBuf;
        use std::process::ExitCode;

        #[test]
        fn prints_the_parent_receipt() {
            parent_receipt("0123456789abcdef");
        }

        #[test]
        fn dispatches_internal_parallel_coordinator_and_rejects_bad_arity() {
            use crate::cli::CliError;

            let passed = request(&["__parallel", "/tmp/rti-run"], &sample(Status::Passed));
            assert_eq!(passed.code.expect("parallel pass"), ExitCode::SUCCESS);
            assert_eq!(passed.parallel.as_deref(), Some("/tmp/rti-run"));
            assert_eq!(
                (passed.capture_called, passed.selections, passed.oracle),
                (false, Vec::new(), None)
            );
            let survived = request(&["__parallel", "/tmp/rti-run"], &sample(Status::Survived));
            assert_eq!(survived.code.expect("parallel findings"), ExitCode::FAILURE);
            assert_eq!(survived.parallel.as_deref(), Some("/tmp/rti-run"));
            let failed = request_with(&["__parallel", "/tmp/rti-run"], None, None);
            let _io_err = failed.code.expect_err("parallel coordinator error");
            assert_eq!(failed.parallel.as_deref(), Some("/tmp/rti-run"));
            for bad in [&["__parallel"][..], &["__parallel", "/tmp/a", "extra"][..]] {
                let rejected = request(bad, &sample(Status::Passed));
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
            let report = sample(Status::Survived);
            let response = request(&["--json", "HEAD"], &report);
            assert_eq!(response.code.expect("reported status"), ExitCode::FAILURE);
            assert_eq!(response.selections, [Some(String::from("HEAD"))]);
            assert_eq!(
                response
                    .output
                    .strip_suffix('\n')
                    .map(|line| serde_json::from_str::<Value>(line).expect("JSON")),
                Some(serde_json::to_value(&report).expect("serialize report"))
            );

            let mut diagnosis_verif = sample_verification(false);
            diagnosis_verif
                .mutants
                .first_mut()
                .expect("fixture mutant")
                .detail = Value::String("assertion rejected".into());
            let mut diagnosis = sample(Status::Incomplete);
            diagnosis.outcome = RunOutcome::incomplete(
                Some(non_blank("diagnostic")),
                RetainedEvidence {
                    detail: RunEvidence::Verification(diagnosis_verif),
                    foundation_checks: Vec::new(),
                    skipped: Vec::new(),
                },
            )
            .expect("incomplete");
            assert!(
                request(&[], &diagnosis)
                    .output
                    .contains("m f proof assertion rejected\n")
            );

            let human = request(&[], &sample(Status::Passed));
            assert_eq!(human.code.expect("clean run"), ExitCode::SUCCESS);
            assert_eq!(human.selections, [None]);
            assert_eq!(
                human.output,
                format!(
                    "RTI passed for fixture (working tree {SAMPLE_TREE})\ncoverage pub_fn covered (unit=true, property=true, combined=true)\ncoverage priv_fn [private] covered (clients=1, combined=true)\nm f proof {{\"proof\":42}}\nEvents: journal\n"
                )
            );
            assert!(!human.output.contains("diagnostic\n"));

            let incomplete_human = request(&[], &sample(Status::Incomplete));
            assert_eq!(
                incomplete_human.code.expect("incomplete"),
                ExitCode::from(2)
            );
            assert_eq!(
                incomplete_human.output,
                format!(
                    "RTI incomplete for fixture (working tree {SAMPLE_TREE})\ndiagnostic\ncoverage pub_fn covered (unit=true, property=true, combined=true)\ncoverage priv_fn [private] uncovered (clients=0, combined=false)\nm f proof {{\"proof\":42}}\nEvents: journal\n"
                )
            );

            let mut skipped_evidence = sample_verification_evidence(true);
            skipped_evidence.skipped.push(SkippedFile {
                path: PathBuf::from("tests/integration/a.rs"),
                reason: SkipReason::NonProduction(NonProductionReason::NonProductionCargoTarget),
            });
            let mut with_skipped = sample(Status::Passed);
            with_skipped.outcome = RunOutcome::completed(skipped_evidence).expect("passed");
            assert!(!request(&[], &with_skipped).output.contains("skipped "));
            assert!(
                request(&["--verbose"], &with_skipped)
                    .output
                    .contains("skipped tests/integration/a.rs (non-production Cargo target)\n")
            );
            assert_eq!(
                request(&[], &sample(Status::Superseded))
                    .code
                    .expect("superseded"),
                ExitCode::from(2)
            );
        }

        #[test]
        fn serializes_canonical_alphabetical_json_wire_golden() {
            // Coverage passes on both public and private rows before mutation finds a surviving mutant.
            let mut populated_verif = sample_verification(true);
            populated_verif
                .zero_mutant_functions
                .push(ZeroMutantFunction::no_viable_sites(
                    SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                    FunctionIdentity::try_new("pkg::noop".to_owned()).expect("valid fn"),
                ));
            populated_verif.mutants = vec![MutantReport {
                detail: json!({"unit": "ok"}),
                evidence: CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived),
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                function: FunctionIdentity::try_new("pkg::check".to_owned()).expect("valid fn"),
                id: MutantId::try_new("m-1".to_owned()).expect("valid id"),
                location: Some(SourceLocation {
                    column: NonZeroUsize::new(9).expect("9 > 0"),
                    line: NonZeroUsize::new(12).expect("12 > 0"),
                }),
                original: ">".to_owned(),
                replacement: ">=".to_owned(),
            }];
            let populated_evidence = RetainedEvidence {
                detail: RunEvidence::Verification(populated_verif),
                foundation_checks: Vec::new(),
                skipped: vec![SkippedFile {
                    path: PathBuf::from("docs/guide.md"),
                    reason: SkipReason::AuxiliaryNonRustFile,
                }],
            };
            let mut populated = sample(Status::Passed);
            populated.outcome = RunOutcome::completed(populated_evidence).expect("survived");
            let cov_json = request(&["--json"], &populated);
            assert_eq!(cov_json.code.expect("survived"), ExitCode::FAILURE);
            let expected_cov_golden = concat!(
                r#"{"coverage":["#,
                r#"{"combined":{"covered":true,"metrics":{"branches":{"missed":0,"total":1},"functions":{"missed":0,"total":1},"lines":{"missed":0,"total":1},"regions":{"missed":0,"total":1}}},"combined_passed":true,"file":"src/lib.rs","function":"pub_fn","package":"pkg","passed":true,"property":{"covered":true,"metrics":{"branches":{"missed":0,"total":1},"functions":{"missed":0,"total":1},"lines":{"missed":0,"total":1},"regions":{"missed":0,"total":1}},"tests_run":["proptests::pub_fn::case"]},"span_lines":[1,3],"target":"pkg","unit":{"covered":true,"metrics":{"branches":{"missed":0,"total":1},"functions":{"missed":0,"total":1},"lines":{"missed":0,"total":1},"regions":{"missed":0,"total":1}},"tests_run":["tests::pub_fn::case"]},"visibility":"public"},"#,
                r#"{"combined_clients":["tests::pub_fn::"],"combined_passed":true,"covering_clients":["tests::pub_fn::"],"file":"src/lib.rs","function":"priv_fn","package":"pkg","passed":true,"property_clients":["proptests::pub_fn::"],"span_lines":[4,6],"target":"pkg","unit_clients":["tests::pub_fn::"],"visibility":"private"}"#,
                r#"],"events":"journal","foundation_checks":[],"mutants":[{"closed":false,"column":9,"detail":{"unit":"ok"},"evidence":{"suites":["killed","survived"]},"file":"src/lib.rs","function":"pkg::check","id":"m-1","line":12,"original":">","outcome":"suites","property":"survived","replacement":">=","unit":"killed"}],"scope":[],"selection":"fixture","skipped":[{"path":"docs/guide.md","reason":"auxiliary non-Rust file"}],"status":"survived","working_tree":"0123456789abcdef0123456789abcdef01234567","zero_mutant_functions":[{"file":"src/lib.rs","function":"pkg::noop","reason":"no viable mutation sites"}]}"#,
                "\n",
            );
            assert_eq!(cov_json.output, expected_cov_golden);

            let mut fast = fast_sample(TestsReport {
                failures: vec![TestBatchFailure {
                    incomplete_tests: None,
                    output: "boom".to_owned(),
                    package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                    target: "pkg".to_owned(),
                    tests: 2,
                }],
                missing: vec!["missing unit tests for pkg::f".to_owned()],
                property_tests: 1,
                unit_tests: 2,
            });
            fast.scope_request = Some(ScopeRequest::Function {
                file: "src/lib.rs".to_owned(),
                function: "pkg::f".to_owned(),
            });
            let fast_json = request(&["--json", "--fast"], &fast);
            assert_eq!(fast_json.code.expect("failed"), ExitCode::FAILURE);
            let expected_fast_golden = concat!(
                r#"{"events":"journal","foundation_checks":[],"mutants":[],"scope":[],"scope_request":{"file":"src/lib.rs","function":"pkg::f","kind":"function"},"selection":"fixture","status":"failed","tests":{"failures":[{"output":"boom","package":"pkg","target":"pkg","tests":2}],"missing":["missing unit tests for pkg::f"],"passed":false,"property_tests":1,"unit_tests":2},"working_tree":"0123456789abcdef0123456789abcdef01234567"}"#,
                "\n",
            );
            assert_eq!(fast_json.output, expected_fast_golden);
        }

        #[test]
        fn formats_surviving_mutant_rows_and_missing_tree_metadata() {
            let mut no_tree_verif = sample_verification(false);
            no_tree_verif
                .zero_mutant_functions
                .push(ZeroMutantFunction::no_viable_sites(
                    SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                    FunctionIdentity::try_new("pkg::noop".to_owned()).expect("valid fn"),
                ));
            let mut no_tree = sample(Status::Incomplete);
            no_tree.working_tree = None;
            no_tree.events = None;
            no_tree.outcome = RunOutcome::incomplete(
                Some(non_blank("diagnostic")),
                RetainedEvidence {
                    detail: RunEvidence::Verification(no_tree_verif),
                    foundation_checks: Vec::new(),
                    skipped: Vec::new(),
                },
            )
            .expect("incomplete");
            let no_tree_out = request(&[], &no_tree).output;
            assert!(no_tree_out.starts_with("RTI incomplete for fixture (working tree unknown)\n"));
            assert!(
                no_tree_out
                    .contains("zero-mutants pkg::noop (src/lib.rs): no viable mutation sites\n")
            );
            assert!(!no_tree_out.contains("Events:"));

            let line = NonZeroUsize::new(12).expect("12 > 0");
            let column = NonZeroUsize::new(9).expect("9 > 0");
            let mut survived_verif = sample_verification(false);
            survived_verif.mutants = vec![
                MutantReport {
                    detail: json!({"status": "survived"}),
                    evidence: CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived),
                    file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                    function: FunctionIdentity::try_new("pkg::check".to_owned()).expect("valid fn"),
                    id: MutantId::try_new("m-1".to_owned()).expect("valid id"),
                    location: Some(SourceLocation { column, line }),
                    original: ">".to_owned(),
                    replacement: ">=".to_owned(),
                },
                MutantReport {
                    detail: json!({"status": "survived"}),
                    evidence: CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Killed),
                    file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                    function: FunctionIdentity::try_new("pkg::check".to_owned()).expect("valid fn"),
                    id: MutantId::try_new("m-2".to_owned()).expect("valid id"),
                    location: None,
                    original: "+".to_owned(),
                    replacement: "-".to_owned(),
                },
                MutantReport {
                    detail: json!({"status": "survived"}),
                    evidence: CheckEvidence::Suites(
                        UnitOutcome::Survived,
                        PropertyOutcome::Survived,
                    ),
                    file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                    function: FunctionIdentity::try_new("pkg::check".to_owned()).expect("valid fn"),
                    id: MutantId::try_new("m-3".to_owned()).expect("valid id"),
                    location: None,
                    original: "==".to_owned(),
                    replacement: "!=".to_owned(),
                },
                MutantReport {
                    detail: json!({"status": "open"}),
                    evidence: CheckEvidence::Open,
                    file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                    function: FunctionIdentity::try_new("pkg::check".to_owned()).expect("valid fn"),
                    id: MutantId::try_new("m-4".to_owned()).expect("valid id"),
                    location: None,
                    original: "true".to_owned(),
                    replacement: "false".to_owned(),
                },
            ];
            let mut survived = sample(Status::Survived);
            survived.outcome = RunOutcome::completed(RetainedEvidence {
                detail: RunEvidence::Verification(survived_verif),
                foundation_checks: Vec::new(),
                skipped: Vec::new(),
            })
            .expect("survived");
            let survived_out = request(&[], &survived).output;
            assert!(
                survived_out
                    .contains("SURVIVED src/lib.rs:12:9 [property] m-1 pkg::check: > => >=\n")
            );
            assert!(survived_out.contains("SURVIVED src/lib.rs [unit] m-2 pkg::check: + => -\n"));
            assert!(
                survived_out
                    .contains("SURVIVED src/lib.rs [unit/property] m-3 pkg::check: == => !=\n")
            );
            assert!(
                survived_out.contains("SURVIVED src/lib.rs [open] m-4 pkg::check: true => false\n")
            );
        }

        #[test]
        fn qualifies_colliding_coverage_rows_by_file() {
            let mut colliding_verif = sample_verification(false);
            colliding_verif.coverage = Some(vec![
                public_coverage_row("src/lib.rs", "run", true, true, true),
                public_coverage_row("src/main.rs", "run", true, false, false),
                public_coverage_row("src/other.rs", "unique_fn", true, true, true),
            ]);
            let mut colliding_cov = sample(Status::Survived);
            colliding_cov.outcome = RunOutcome::completed(RetainedEvidence {
                detail: RunEvidence::Verification(colliding_verif),
                foundation_checks: Vec::new(),
                skipped: Vec::new(),
            })
            .expect("survived");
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
            let mut fail_fast_verif = sample_verification(false);
            fail_fast_verif.coverage = Some(vec![public_coverage_row(
                "src/lib.rs",
                "run",
                true,
                false,
                false,
            )]);
            let mut fail_fast = sample(Status::Survived);
            fail_fast.scope = vec![
                scope_entry("src/lib.rs", "run"),
                scope_entry("src/main.rs", "run"),
            ];
            fail_fast.outcome = RunOutcome::completed(RetainedEvidence {
                detail: RunEvidence::Verification(fail_fast_verif),
                foundation_checks: Vec::new(),
                skipped: Vec::new(),
            })
            .expect("survived");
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
            let passed = sample(Status::Passed);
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
        }

        #[test]
        fn formats_passing_and_failing_aggregate_test_summaries() {
            let failed_tests = fast_sample(TestsReport {
                failures: vec![TestBatchFailure {
                    incomplete_tests: None,
                    output: "boom".to_owned(),
                    package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                    target: "pkg".to_owned(),
                    tests: 3,
                }],
                missing: vec!["missing property tests for pkg::f".to_owned()],
                property_tests: 1,
                unit_tests: 2,
            });
            let reply = request(&["--no-coverage", "--no-mutate"], &failed_tests);
            assert_eq!(reply.code.expect("failed test status"), ExitCode::FAILURE);
            assert!(!reply.output.contains("coverage "));
            assert!(!reply.output.contains("diagnostic\n"));
            assert!(reply.output.contains("tests failed (2 unit, 1 property)\n"));
            assert!(reply.output.contains("missing property tests for pkg::f\n"));
            assert!(reply.output.contains("FAILED pkg/pkg: boom\n"));

            let passing_tests = fast_sample(TestsReport {
                failures: Vec::new(),
                missing: Vec::new(),
                property_tests: 2,
                unit_tests: 3,
            });
            let pass_reply = request(&["--fast"], &passing_tests);
            assert_eq!(
                pass_reply.code.expect("passed test status"),
                ExitCode::SUCCESS
            );
            assert!(!pass_reply.output.contains("coverage "));
            assert!(!pass_reply.output.contains("diagnostic\n"));
            assert!(
                pass_reply
                    .output
                    .contains("tests passed (3 unit, 2 property)\n")
            );
        }

        #[test]
        fn distinguishes_help_oracles_and_invalid_arguments() {
            for args in [["--help"], ["-h"]] {
                let reply = request_with(&args, None, None);
                assert_eq!(reply.code.expect("help"), ExitCode::SUCCESS);
                assert!(reply.output.starts_with("Usage: rti "));
                assert!(reply.output.contains(
                    "--function FILE QUALIFIED_NAME [--function FILE QUALIFIED_NAME ...]"
                ));
                assert_eq!(reply.selections, []);
            }
            for args in [["--version"], ["-V"]] {
                let reply = request_with(&args, None, None);
                assert_eq!(reply.code.expect("version"), ExitCode::SUCCESS);
                assert_eq!(reply.output, format!("rti {}\n", env!("CARGO_PKG_VERSION")));
                assert_eq!(reply.selections, []);
            }
            let reply = request_with(&["__oracle", "here", "mutant", "m1"], None, None);
            assert_eq!(reply.code.expect("oracle success"), ExitCode::SUCCESS);
            assert_eq!(
                reply.oracle,
                Some((
                    "here".into(),
                    super::super::OracleRequest::parse("mutant", "m1").expect("valid request"),
                ))
            );
            let bad_oracle = request_with(&["__oracle", "here", "unknown", "m1"], None, None);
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
                let invalid = request_with(&args, None, None);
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
            cases, explicit, fast_sample, invoke_error_paths, non_blank, parent_receipt,
            public_coverage_row, request, request_with, sample, sample_verification, scope_entry,
        };
        use crate::driver::{
            ExecutionMode, MutantReport, RetainedEvidence, RunEvidence, RunOutcome, SkipReason,
            SkippedFile, SourceLocation, TestBatchFailure, TestsReport, ZeroMutantFunction,
        };
        use core::num::NonZeroUsize;
        use proptest::prelude::*;
        use rust_test_isolator::mutation::MutantId;
        use rust_test_isolator::selection::FunctionIdentity;
        use rust_test_isolator::workspace::{PackageName, SourcePath};
        use rust_test_isolator::{CheckEvidence, PropertyOutcome, Status, UnitOutcome};
        use serde_json::{Value, json};
        use std::path::PathBuf;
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
                for (status,code) in [
                    (Status::Passed,ExitCode::SUCCESS),
                    (Status::Survived,ExitCode::FAILURE),
                    (Status::Failed,ExitCode::FAILURE),
                    (Status::Incomplete,ExitCode::from(2)),
                    (Status::Superseded,ExitCode::from(2)),
                ] {
                    let expected=sample(status);
                    let expected_json = serde_json::to_value(&expected).expect("serialize");
                    let args=if flag_first {["--json",&reference]} else {[&reference,"--json"]};
                    let reply=request(&args,&expected);
                    prop_assert_eq!(reply.code.expect("status"),code);
                    prop_assert_eq!(reply.selections,[Some(reference.clone())]);
                    prop_assert_eq!(serde_json::from_str::<Value>(&reply.output).expect("JSON"),expected_json);
                    let human=request(&[&reference],&sample(status));
                    let proof_line = "proof {\"proof\":42}\n";
                    if status == Status::Superseded {
                        prop_assert!(human.output.contains("diagnostic\n"));
                        prop_assert!(!human.output.contains("coverage "));
                        prop_assert!(!human.output.contains(proof_line));
                        prop_assert!(human.output.ends_with("Events: journal\n"));
                        continue;
                    }
                    if status == Status::Failed {
                        prop_assert!(!human.output.contains("diagnostic\n"));
                        prop_assert!(!human.output.contains("coverage "));
                        prop_assert!(human.output.contains("tests failed (1 unit, 1 property)\n"));
                        prop_assert!(human.output.contains("FAILED pkg/pkg: boom\n"));
                        prop_assert!(human.output.ends_with("Events: journal\n"));
                        continue;
                    }
                    let mut message_verif = sample_verification(status == Status::Passed);
                    message_verif
                        .mutants
                        .first_mut()
                        .expect("fixture mutant")
                        .detail = Value::String(reference.clone());
                    let message_evidence = RetainedEvidence {
                        detail: RunEvidence::Verification(message_verif),
                        foundation_checks: Vec::new(),
                        skipped: Vec::new(),
                    };
                    let mut message = sample(status);
                    message.outcome = if status == Status::Incomplete {
                        RunOutcome::incomplete(Some(non_blank("diagnostic")), message_evidence)
                            .expect("incomplete")
                    } else {
                        RunOutcome::completed(message_evidence).expect("valid status")
                    };
                    let expected_line=format!("m f proof {reference}");
                    prop_assert!(request(&[&reference],&message).output.lines().any(|line| line==expected_line));
                    if status == Status::Incomplete {
                        prop_assert!(human.output.contains("diagnostic\n"));
                    } else {
                        prop_assert!(!human.output.contains("diagnostic\n"));
                    }
                    prop_assert!(human.output.contains("coverage pub_fn covered (unit=true, property=true, combined=true)\n"));
                    if status == Status::Passed {
                        prop_assert!(human.output.contains("coverage priv_fn [private] covered (clients=1, combined=true)\n"));
                    } else {
                        prop_assert!(human.output.contains("coverage priv_fn [private] uncovered (clients=0, combined=false)\n"));
                    }
                    prop_assert!(human.output.contains(proof_line));
                    prop_assert!(human.output.ends_with("Events: journal\n"));
                }
                let mut colliding_verif = sample_verification(false);
                colliding_verif.coverage = Some(vec![
                    public_coverage_row("src/lib.rs", &reference, true, false, false),
                    public_coverage_row("src/other.rs", "unique_fn", true, true, true),
                ]);
                colliding_verif.zero_mutant_functions.push(
                    ZeroMutantFunction::no_viable_sites(
                        SourcePath::try_new("src/main.rs".to_owned()).expect("valid file"),
                        FunctionIdentity::try_new(reference.clone()).expect("valid fn"),
                    ),
                );
                colliding_verif.mutants = vec![
                    MutantReport {
                        detail: json!({"status": "survived"}),
                        evidence: CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Survived),
                        file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                        function: FunctionIdentity::try_new(reference.clone()).expect("valid fn"),
                        id: MutantId::try_new("m-1".to_owned()).expect("valid id"),
                        location: Some(SourceLocation {
                            column: NonZeroUsize::MIN,
                            line: NonZeroUsize::MIN,
                        }),
                        original: ">".to_owned(),
                        replacement: ">=".to_owned(),
                    },
                    MutantReport {
                        detail: json!({"status": "survived"}),
                        evidence: CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Killed),
                        file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                        function: FunctionIdentity::try_new(reference.clone()).expect("valid fn"),
                        id: MutantId::try_new("m-2".to_owned()).expect("valid id"),
                        location: None,
                        original: "+".to_owned(),
                        replacement: "-".to_owned(),
                    },
                    MutantReport {
                        detail: json!({"status": "survived"}),
                        evidence: CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived),
                        file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                        function: FunctionIdentity::try_new(reference.clone()).expect("valid fn"),
                        id: MutantId::try_new("m-3".to_owned()).expect("valid id"),
                        location: None,
                        original: "-".to_owned(),
                        replacement: "+".to_owned(),
                    },
                    MutantReport {
                        detail: json!({"status": "open"}),
                        evidence: CheckEvidence::Open,
                        file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                        function: FunctionIdentity::try_new(reference.clone()).expect("valid fn"),
                        id: MutantId::try_new("m-4".to_owned()).expect("valid id"),
                        location: None,
                        original: "a".to_owned(),
                        replacement: "b".to_owned(),
                    },
                    MutantReport {
                        detail: json!("lint_ok"),
                        evidence: CheckEvidence::EquivalentByLint,
                        file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                        function: FunctionIdentity::try_new(reference.clone()).expect("valid fn"),
                        id: MutantId::try_new("m-5".to_owned()).expect("valid id"),
                        location: None,
                        original: "x".to_owned(),
                        replacement: "y".to_owned(),
                    },
                    MutantReport {
                        detail: json!("proof_ok"),
                        evidence: CheckEvidence::Proof,
                        file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                        function: FunctionIdentity::try_new(reference.clone()).expect("valid fn"),
                        id: MutantId::try_new("m-6".to_owned()).expect("valid id"),
                        location: None,
                        original: "x".to_owned(),
                        replacement: "y".to_owned(),
                    },
                    MutantReport {
                        detail: json!("struct_ok"),
                        evidence: CheckEvidence::Structure,
                        file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                        function: FunctionIdentity::try_new(reference.clone()).expect("valid fn"),
                        id: MutantId::try_new("m-7".to_owned()).expect("valid id"),
                        location: None,
                        original: "x".to_owned(),
                        replacement: "y".to_owned(),
                    },
                    MutantReport {
                        detail: json!("suites_ok"),
                        evidence: CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed),
                        file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid file"),
                        function: FunctionIdentity::try_new(reference.clone()).expect("valid fn"),
                        id: MutantId::try_new("m-8".to_owned()).expect("valid id"),
                        location: None,
                        original: "x".to_owned(),
                        replacement: "y".to_owned(),
                    },
                ];
                let colliding_evidence = RetainedEvidence {
                    detail: RunEvidence::Verification(colliding_verif),
                    foundation_checks: Vec::new(),
                    skipped: vec![SkippedFile {
                        path: PathBuf::from(format!("docs/{reference}.md")),
                        reason: SkipReason::AuxiliaryNonRustFile,
                    }],
                };
                let mut colliding = sample(Status::Survived);
                colliding.scope = vec![
                    scope_entry("src/lib.rs", &reference),
                    scope_entry("src/main.rs", &reference),
                    scope_entry("src/other.rs", "unique_fn"),
                ];
                colliding.outcome = RunOutcome::completed(colliding_evidence).expect("survived");
                let non_verbose_out = request(&[], &colliding).output;
                prop_assert!(!non_verbose_out.contains("skipped "));
                let colliding_out = request(&["--verbose"], &colliding).output;
                let expected_lines = [
                    format!("coverage {reference} in src/lib.rs uncovered (unit=true, property=false, combined=false)\n"),
                    "coverage unique_fn covered (unit=true, property=true, combined=true)\n".to_owned(),
                    format!("skipped docs/{reference}.md (auxiliary non-Rust file)\n"),
                    format!("zero-mutants {reference} (src/main.rs): no viable mutation sites\n"),
                    format!("SURVIVED src/lib.rs:1:1 [unit/property] m-1 {reference}: > => >=\n"),
                    format!("SURVIVED src/lib.rs [unit] m-2 {reference}: + => -\n"),
                    format!("SURVIVED src/lib.rs [property] m-3 {reference}: - => +\n"),
                    format!("SURVIVED src/lib.rs [open] m-4 {reference}: a => b\n"),
                    format!("m-5 {reference} equivalent_by_lint lint_ok\n"),
                    format!("m-6 {reference} proof proof_ok\n"),
                    format!("m-7 {reference} structure struct_ok\n"),
                    format!("m-8 {reference} suites suites_ok\n"),
                ];
                for expected in expected_lines {
                    prop_assert!(colliding_out.contains(&expected));
                }

                let mut pre_capture = sample(Status::Incomplete);
                pre_capture.working_tree = None;
                pre_capture.events = None;
                let pre_capture_out = request(&[], &pre_capture).output;
                prop_assert!(pre_capture_out.starts_with("RTI incomplete for fixture (working tree unknown)\n"));
                prop_assert!(!pre_capture_out.contains("Events:"));

                let mut empty_scope_verif = sample_verification(false);
                empty_scope_verif.coverage = Some(vec![
                    public_coverage_row("src/lib.rs", &reference, true, true, true),
                    public_coverage_row("src/main.rs", &reference, true, false, false),
                ]);
                let mut empty_scope_colliding = sample(Status::Survived);
                empty_scope_colliding.scope.clear();
                empty_scope_colliding.outcome = RunOutcome::completed(RetainedEvidence {
                    detail: RunEvidence::Verification(empty_scope_verif),
                    foundation_checks: Vec::new(),
                    skipped: Vec::new(),
                })
                .expect("survived");
                let empty_scope_out = request(&[], &empty_scope_colliding).output;
                let expected_lib_cov = format!(
                    "coverage {reference} in src/lib.rs covered (unit=true, property=true, combined=true)\n"
                );
                let expected_main_cov = format!(
                    "coverage {reference} in src/main.rs uncovered (unit=true, property=false, combined=false)\n"
                );
                prop_assert!(empty_scope_out.contains(&expected_lib_cov));
                prop_assert!(empty_scope_out.contains(&expected_main_cov));

                let fast_pass = fast_sample(TestsReport {
                    failures: Vec::new(),
                    missing: Vec::new(),
                    property_tests: 2,
                    unit_tests: 3,
                });
                let fast_pass_out = request(&["--fast"], &fast_pass).output;
                prop_assert!(!fast_pass_out.contains("coverage "));
                prop_assert!(!fast_pass_out.contains("diagnostic\n"));
                prop_assert!(fast_pass_out.contains("tests passed (3 unit, 2 property)\n"));

                let fast_fail = fast_sample(TestsReport {
                    failures: vec![TestBatchFailure {
                        incomplete_tests: None,
                        output: reference.clone(),
                        package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                        target: "pkg".to_owned(),
                        tests: 1,
                    }],
                    missing: vec![format!("missing unit tests for {reference}")],
                    property_tests: 0,
                    unit_tests: 1,
                });
                let fast_fail_out = request(&["--fast"], &fast_fail).output;
                let expected_missing = format!("  missing unit tests for {reference}\n");
                let expected_failed = format!("FAILED pkg/pkg: {reference}\n");
                prop_assert!(!fast_fail_out.contains("coverage "));
                prop_assert!(!fast_fail_out.contains("diagnostic\n"));
                prop_assert!(fast_fail_out.contains("tests failed (1 unit, 0 property)\n"));
                prop_assert!(fast_fail_out.contains(&expected_missing));
                prop_assert!(fast_fail_out.contains(&expected_failed));
                let help=request_with(&["-h"],None,None);
                prop_assert_eq!(help.selections,Vec::<Option<String>>::new());
                prop_assert!(help.output.contains("Usage: rti "));
                let callback=request_with(&["__oracle",&reference,"baseline","package"],None,None);
                let short_oracle = matches!(
                    request_with(&["__oracle", &reference], None, None).code,
                    Err(CliError::OracleArgsRequired)
                );
                prop_assert!(short_oracle);
                let bad_oracle = request_with(&["__oracle", &reference, "unknown", "m1"], None, None);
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
                    let invalid=request_with(&args,None,None);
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
                let passed = sample(Status::Passed);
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

                let report = sample(if survived { Status::Survived } else { Status::Passed });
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
