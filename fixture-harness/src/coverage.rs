//! The cargo-llvm-cov plus nextest composition and LLVM coverage JSON
//! contracts (ARCHITECTURE Section 10.2, blockers 6 and 7).
//!
//! Proven against cargo-llvm-cov 0.8.7 driving cargo-nextest 0.9.122:
//!
//! - branch coverage needs the unstable `-Z coverage-options=branch`
//!   flag, so `--branch` refuses on stable and requires the pinned
//!   nightly; plain function/line/region coverage works on stable but
//!   then every `branches` array is empty and the branch summary count
//!   is zero, indistinguishable from branch-free code, so branch
//!   enforcement must verify the toolchain pin first;
//! - the export document is `llvm.coverage.json.export` version 3.1.0
//!   on both the pinned stable and nightly toolchains;
//! - a branch record carries a taken count and a not-taken count, and
//!   the summary's `notcovered` equals the number of zero-count sides
//!   across the file's branch records;
//! - function records use mangled names, so attribution to source
//!   functions must go through `filenames` plus region spans; and
//! - one coverage task owns three disjoint paths: the workspace copy,
//!   the `CARGO_TARGET_DIR` (profiles live below it), and the report
//!   path, so concurrent tasks share no artifact state.

#![expect(
    clippy::implicit_return,
    reason = "the harness uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible parsing is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the export document from root to leaf records"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]

use core::error;
use core::fmt;
use serde::Deserialize;

/// The pinned nightly toolchain branch coverage was proven on; its
/// rustc reports itself as `rustc 1.100.0-nightly (2e2b193f8
/// 2026-09-02)`.
pub const BRANCH_COVERAGE_TOOLCHAIN: &str = "nightly-2026-09-03";

/// The one accepted export document type.
pub const EXPORT_TYPE: &str = "llvm.coverage.json.export";

/// The one accepted export document version.
pub const EXPORT_VERSION: &str = "3.1.0";

/// One failure while parsing a coverage export.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[non_exhaustive]
#[derive(Debug)]
pub enum Error {
    /// The export did not match the proven schema.
    Parse {
        /// The underlying deserialization error.
        source: serde_json::Error,
    },
    /// The export declared a type or version this parser has not
    /// proven, so it is refused rather than guessed at.
    UnsupportedSchema {
        /// The declared document type.
        kind: String,
        /// The declared document version.
        version: String,
    },
}

impl fmt::Display for Error {
    #[inline]
    #[expect(
        clippy::use_debug,
        reason = "an unproven document's declared type and version are untrusted; Debug formatting escapes them"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { source } => {
                write!(
                    f,
                    "coverage export did not match the proven schema: {source}"
                )
            }
            Self::UnsupportedSchema { kind, version } => {
                write!(
                    f,
                    "coverage export {kind:?} version {version:?} is not the proven \
                     {EXPORT_TYPE:?} version {EXPORT_VERSION:?}"
                )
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
            Self::Parse { source } => Some(source),
            Self::UnsupportedSchema { .. } => None,
        }
    }
}

/// One parsed LLVM coverage JSON export document.
#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct Export {
    /// The export payloads; the proven captures carry exactly one.
    pub data: Vec<Data>,

    /// The declared document type.
    #[serde(rename = "type")]
    pub kind: String,

    /// The declared document version.
    pub version: String,
}

/// One export payload.
#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct Data {
    /// Per-file coverage, one record per instrumented source file.
    pub files: Vec<File>,

    /// Per-generated-function coverage; names are mangled and generic
    /// functions may appear once per monomorphization.
    pub functions: Vec<Function>,

    /// The payload-wide summary.
    pub totals: Summary,
}

/// One instrumented source file's coverage.
#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct File {
    /// The absolute source path as the tool recorded it.
    pub filename: String,

    /// The file's branch records; empty without `--branch` on the
    /// pinned nightly.
    pub branches: Vec<Branch>,

    /// The file's line-granular coverage segments.
    pub segments: Vec<Segment>,

    /// The file's summary.
    pub summary: Summary,
}

impl File {
    /// The number of zero-count branch sides in the file; proven equal
    /// to the file summary's not-covered branch tally.
    #[inline]
    #[must_use]
    #[expect(
        clippy::expect_used,
        clippy::missing_panics_doc,
        reason = "each branch record contributes at most two sides, so the checked sum cannot overflow u64 and the panic is unreachable"
    )]
    pub fn uncovered_branch_sides(&self) -> u64 {
        self.branches
            .iter()
            .map(Branch::uncovered_sides)
            .try_fold(u64::MIN, u64::checked_add)
            .expect(
                "each branch record contributes at most two sides, so the sum cannot overflow u64",
            )
    }
}

/// One generated function's coverage.
#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct Function {
    /// The mangled symbol name; source attribution must use
    /// `filenames` and region spans instead.
    pub name: String,

    /// The function's execution count.
    pub count: u64,

    /// The function's source regions.
    pub regions: Vec<Region>,

    /// The function's branch records.
    pub branches: Vec<Branch>,

    /// The source files the function's regions reference.
    pub filenames: Vec<String>,
}

/// One dimension tally inside a summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Tally {
    /// The number of countable items in the dimension.
    pub count: u64,

    /// The number of covered items in the dimension.
    pub covered: u64,
}

/// One summary across the four enforced dimensions; percentages are
/// deliberately not modeled (IDEA Section 5.5).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Summary {
    /// The branch-side tally; zero count without branch
    /// instrumentation.
    pub branches: Tally,

    /// The function tally.
    pub functions: Tally,

    /// The per-monomorphization tally.
    pub instantiations: Tally,

    /// The line tally.
    pub lines: Tally,

    /// The region tally.
    pub regions: Tally,
}

/// One branch record: `[line_start, column_start, line_end,
/// column_end, execution_count, false_execution_count, file_id,
/// expanded_file_id, kind]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Branch(
    /// The branch condition's starting line.
    pub u64,
    /// The branch condition's starting column.
    pub u64,
    /// The branch condition's ending line.
    pub u64,
    /// The branch condition's ending column.
    pub u64,
    /// The taken-side execution count.
    pub u64,
    /// The not-taken-side execution count.
    pub u64,
    /// The record's file index.
    pub u64,
    /// The record's expanded-file index.
    pub u64,
    /// The LLVM region kind; `4` marks a branch region.
    pub u64,
);

impl Branch {
    /// The branch condition's starting line.
    #[inline]
    #[must_use]
    pub const fn line_start(&self) -> u64 {
        self.0
    }

    /// The taken-side execution count.
    #[inline]
    #[must_use]
    pub const fn execution_count(&self) -> u64 {
        self.4
    }

    /// The not-taken-side execution count.
    #[inline]
    #[must_use]
    pub const fn false_execution_count(&self) -> u64 {
        self.5
    }

    /// The number of the record's two sides with a zero count; each
    /// uncovered side is one enforceable branch finding.
    #[inline]
    #[must_use]
    pub const fn uncovered_sides(&self) -> u64 {
        match (
            self.execution_count() == 0,
            self.false_execution_count() == 0,
        ) {
            (true, true) => 2,
            (true, false) | (false, true) => 1,
            (false, false) => 0,
        }
    }
}

/// One coverage segment: `[line, column, count, has_count,
/// is_region_entry, is_gap_region]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Segment(
    /// The segment's line.
    pub u64,
    /// The segment's column.
    pub u64,
    /// The segment's execution count.
    pub u64,
    /// Whether the segment carries a count.
    pub bool,
    /// Whether the segment enters a region.
    pub bool,
    /// Whether the segment is a gap region.
    pub bool,
);

/// One function region: `[line_start, column_start, line_end,
/// column_end, execution_count, file_id, expanded_file_id, kind]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Region(
    /// The region's starting line.
    pub u64,
    /// The region's starting column.
    pub u64,
    /// The region's ending line.
    pub u64,
    /// The region's ending column.
    pub u64,
    /// The region's execution count.
    pub u64,
    /// The region's file index.
    pub u64,
    /// The region's expanded-file index.
    pub u64,
    /// The LLVM region kind; `0` marks a code region.
    pub u64,
);

impl Region {
    /// The region's execution count.
    #[inline]
    #[must_use]
    pub const fn execution_count(&self) -> u64 {
        self.4
    }
}

/// Parses one coverage export and accepts only the proven document
/// type and version.
///
/// # Errors
///
/// Returns an error when the document does not deserialize or declares
/// an unproven type or version.
#[inline]
pub fn parse_export(json: &str) -> Result<Export, Error> {
    let export: Export = serde_json::from_str(json).map_err(|source| Error::Parse { source })?;
    if export.kind == EXPORT_TYPE && export.version == EXPORT_VERSION {
        Ok(export)
    } else {
        Err(Error::UnsupportedSchema {
            kind: export.kind,
            version: export.version,
        })
    }
}

#[cfg(test)]
/// Coverage contract tests, grouped by contract function: checked-in
/// captures pin the parsed schema, and real-tool runs prove the
/// toolchain requirement and concurrent artifact isolation.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {
    use super::{BRANCH_COVERAGE_TOOLCHAIN, Export, parse_export};
    use crate::workspace::{self, STABLE_TOOLCHAIN, Workspace};
    use std::fs;
    use std::path::Path;

    /// The checked-in nightly `--branch` export of the fixture workspace,
    /// captured from the alpha `describe` unit test alone.
    const BRANCH_NIGHTLY: &str = include_str!("../fixtures/coverage/branch-nightly.json");

    /// The checked-in stable export without `--branch`, captured from the
    /// same single test.
    const NO_BRANCH_STABLE: &str = include_str!("../fixtures/coverage/no-branch-stable.json");

    /// Runs one scrubbed coverage task on the given toolchain: the named
    /// filterset through `cargo llvm-cov … nextest`, with an
    /// invocation-owned target directory and report path, returning the
    /// spawned tool's success and the parsed report when one was written.
    fn coverage_task(
        fixture: &Workspace,
        toolchain: &str,
        branch: bool,
        target: &Path,
        report: &Path,
        filterset: &str,
    ) -> (bool, Option<Export>) {
        let mut command = fixture.cargo(toolchain);
        command.env("CARGO_TARGET_DIR", target).arg("llvm-cov");
        if branch {
            command.arg("--branch");
        }
        command
            .args(["--json", "--output-path"])
            .arg(report)
            .args(["nextest", "-E", filterset]);
        let output = command.output().expect("the tool must spawn");
        let export = fs::read_to_string(report).ok().map(|json| {
            parse_export(&json).expect("a written report must match the proven schema")
        });
        (output.status.success(), export)
    }

    /// The file record for the named fixture crate inside an export.
    fn file_record<'export>(export: &'export Export, crate_dir: &str) -> &'export super::File {
        let data = export.data.first().expect("the export carries one payload");
        let suffix = format!("{crate_dir}/src/lib.rs");
        data.files
            .iter()
            .find(|file| file.filename.ends_with(&suffix))
            .expect("the crate's source file must be instrumented")
    }

    mod parse_export {
        use super::{BRANCH_NIGHTLY, NO_BRANCH_STABLE, file_record, parse_export};

        #[test]
        fn parses_the_captured_nightly_branch_export() {
            let export = parse_export(BRANCH_NIGHTLY).expect("the capture must parse");
            assert_eq!(export.kind, "llvm.coverage.json.export");
            assert_eq!(export.version, "3.1.0");
            let alpha = file_record(&export, "alpha");
            assert_eq!(alpha.summary.branches.count, 4);
            assert_eq!(alpha.summary.branches.covered, 1);
            assert_eq!(alpha.branches.len(), 2);
        }

        #[test]
        fn reports_the_zero_count_branch_side_of_the_untested_arm() {
            let export = parse_export(BRANCH_NIGHTLY).expect("the capture must parse");
            let alpha = file_record(&export, "alpha");
            let condition = alpha
                .branches
                .iter()
                .find(|branch| branch.line_start() == 14)
                .expect("the private-helper condition must carry a branch record");
            assert_eq!(
                condition.execution_count(),
                0,
                "the untested large arm must have a zero taken count"
            );
            assert_eq!(
                condition.false_execution_count(),
                1,
                "the tested small arm must have its exact count"
            );
            assert_eq!(condition.uncovered_sides(), 1);
        }

        #[test]
        fn equates_zero_count_sides_with_the_not_covered_branch_tally() {
            let export = parse_export(BRANCH_NIGHTLY).expect("the capture must parse");
            for crate_dir in ["alpha", "beta"] {
                let file = file_record(&export, crate_dir);
                let not_covered = file
                    .summary
                    .branches
                    .count
                    .checked_sub(file.summary.branches.covered)
                    .expect("covered branches never exceed the count");
                assert_eq!(file.uncovered_branch_sides(), not_covered);
            }
        }

        #[test]
        fn stable_export_without_branch_has_empty_branch_records() {
            let export = parse_export(NO_BRANCH_STABLE).expect("the capture must parse");
            let alpha = file_record(&export, "alpha");
            assert_eq!(
                alpha.branches.len(),
                0,
                "without --branch the branch dimension silently vanishes"
            );
            assert_eq!(alpha.summary.branches.count, 0);
            assert!(
                alpha.summary.lines.covered > 0,
                "line and region coverage still works on stable"
            );
        }

        #[test]
        fn rejects_an_unproven_export_version() {
            let doctored = BRANCH_NIGHTLY.replace("\"version\":\"3.1.0\"", "\"version\":\"9.9.9\"");
            assert!(
                parse_export(&doctored).is_err(),
                "an unproven export version must be refused"
            );
        }

        #[test]
        fn rejects_a_document_outside_the_schema() {
            assert!(
                parse_export("{\"data\":[]}").is_err(),
                "a document without the proven fields must fail parsing"
            );
        }
    }

    mod coverage_task {
        use super::{
            BRANCH_COVERAGE_TOOLCHAIN, STABLE_TOOLCHAIN, Workspace, coverage_task, file_record,
            workspace,
        };
        use std::thread;

        #[test]
        fn branch_coverage_refuses_on_the_pinned_stable_toolchain() {
            let fixture = Workspace::materialize().expect("the fixture workspace must materialize");
            let target =
                workspace::owned_dir("cov-stable-target").expect("the target dir must create");
            let report =
                workspace::owned_dir("cov-stable-report").expect("the report dir must create");
            let (succeeded, _) = coverage_task(
                &fixture,
                STABLE_TOOLCHAIN,
                true,
                target.path(),
                &report.path().join("report.json"),
                "package(=alpha) & test(=tests::describe::one_is_small)",
            );
            assert!(
                !succeeded,
                "--branch needs -Z coverage-options=branch and must refuse on stable"
            );
        }

        #[test]
        fn concurrent_tasks_with_owned_paths_do_not_share_artifacts() {
            let alpha_fixture =
                Workspace::materialize().expect("the fixture workspace must materialize");
            let beta_fixture =
                Workspace::materialize().expect("the fixture workspace must materialize");
            let alpha_target =
                workspace::owned_dir("cov-alpha-target").expect("the target dir must create");
            let beta_target =
                workspace::owned_dir("cov-beta-target").expect("the target dir must create");
            let alpha_report =
                workspace::owned_dir("cov-alpha-report").expect("the report dir must create");
            let beta_report =
                workspace::owned_dir("cov-beta-report").expect("the report dir must create");
            assert_ne!(alpha_target.path(), beta_target.path());

            let (alpha_outcome, beta_outcome) = thread::scope(|scope| {
                let alpha_task = scope.spawn(|| {
                    coverage_task(
                        &alpha_fixture,
                        BRANCH_COVERAGE_TOOLCHAIN,
                        true,
                        alpha_target.path(),
                        &alpha_report.path().join("report.json"),
                        "package(=alpha) & test(=tests::describe::one_is_small)",
                    )
                });
                let beta_task = scope.spawn(|| {
                    coverage_task(
                        &beta_fixture,
                        BRANCH_COVERAGE_TOOLCHAIN,
                        true,
                        beta_target.path(),
                        &beta_report.path().join("report.json"),
                        "package(=beta) & test(=proptests::describe::classification_is_total)",
                    )
                });
                (
                    alpha_task.join().expect("the alpha task must not panic"),
                    beta_task.join().expect("the beta task must not panic"),
                )
            });

            let (alpha_ok, alpha_written) = alpha_outcome;
            let (beta_ok, beta_written) = beta_outcome;
            assert!(alpha_ok, "the alpha task must succeed");
            assert!(beta_ok, "the beta task must succeed");
            let alpha_export = alpha_written.expect("the alpha report must be written");
            let beta_export = beta_written.expect("the beta report must be written");

            // The alpha task ran only alpha's unit test: its report must
            // show the deliberate zero-count branch side, and beta's file
            // must show no execution at all. The beta task ran only beta's
            // property test: its beta branch must be fully covered. Any
            // shared profile or report state would contaminate exactly
            // these counts.
            let alpha_view = file_record(&alpha_export, "alpha");
            let condition = alpha_view
                .branches
                .iter()
                .find(|branch| branch.line_start() == 14)
                .expect("the private-helper condition must carry a branch record");
            assert_eq!(condition.uncovered_sides(), 1);
            assert_eq!(file_record(&alpha_export, "beta").summary.lines.covered, 0);
            assert_eq!(file_record(&beta_export, "alpha").summary.lines.covered, 0);
            let beta_view = file_record(&beta_export, "beta");
            assert_eq!(beta_view.summary.branches.count, 2);
            assert_eq!(beta_view.summary.branches.covered, 2);
        }
    }
}

#[cfg(test)]
/// Coverage record property tests: bounded-exhaustive sweeps over
/// branch-count combinations, grouped by contract function.
#[expect(
    clippy::inline_modules,
    reason = "property tests live inline with the code under test"
)]
mod proptests {
    use super::Branch;

    mod uncovered_sides_properties {
        use super::Branch;

        /// Builds a branch record with the given side counts and neutral
        /// span fields.
        const fn branch(execution_count: u64, false_execution_count: u64) -> Branch {
            Branch(1, 1, 1, 2, execution_count, false_execution_count, 0, 0, 4)
        }

        #[test]
        fn every_count_combination_yields_the_zero_side_total() {
            for taken in 0..4 {
                for not_taken in 0..4 {
                    let record = branch(taken, not_taken);
                    let expected = match (taken, not_taken) {
                        (0, 0) => 2,
                        (0, _) | (_, 0) => 1,
                        _ => 0,
                    };
                    assert_eq!(
                        record.uncovered_sides(),
                        expected,
                        "counts ({taken}, {not_taken})"
                    );
                }
            }
        }

        #[test]
        fn uncovered_sides_never_exceed_the_two_real_sides() {
            for taken in [0, 1, u64::MAX] {
                for not_taken in [0, 1, u64::MAX] {
                    assert!(branch(taken, not_taken).uncovered_sides() <= 2);
                }
            }
        }
    }
}
