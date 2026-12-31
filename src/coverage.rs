//! Isolated per-function LLVM source-based coverage for selected production owners.

#![expect(
    clippy::question_mark_used,
    reason = "propagate subprocess and parsing failures to the run report"
)]
#![expect(
    clippy::single_call_fn,
    reason = "give each coverage phase a clear named boundary"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "present coverage helpers in execution order"
)]

extern crate alloc;

use crate::artifacts::{self, ArtifactsError, validate_cached_targets};
use crate::checkout::{
    Checkout, CheckoutError, GitBlobId, TimedOutput, TimeoutBudget, hash_file, hash_files,
    run_bounded, validate_checkout_file, validate_checkout_symlink,
    validate_rustc_inputs_with_out_dirs,
};
use crate::execution::{
    ArtifactPackageIdError, LibtestStatus, PackageId, PackageIdError, has_result,
    parse_optional_package_id, result_body,
};
use crate::selection::{
    ClientPrefixes, ExternalShorthand, ExternalShorthandTable, FunctionIdentity, OwnerSuites,
    TargetExternalCollisions, TestName, TestPrefix,
};
use crate::workspace::{
    ExternalTestTarget, ExternalTestTargets, PackageName, SourcePath, TargetKey, TargetKind,
    TargetName,
};
use crate::{FunctionSpan, Journal, JournalEvent, SuiteClass};
use alloc::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use alloc::string::FromUtf8Error;
use core::fmt;
use core::iter::repeat_with;
use core::num::NonZeroUsize;
use core::slice;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env::{self, JoinPathsError};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::UNIX_EPOCH;

/// Role of a compiled test binary expected in the coverage binary map.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared across crate-internal coverage error handling without exposing publicly"
)]
pub(crate) enum BinaryRole {
    /// Compiled test binary executed in aggregate mode.
    CompiledTest,
    /// Instrumented binary executed by a coverage client worker.
    CoverageClient,
    /// Built external `[[test]]` binary.
    ExternalTest,
    /// Primary instrumented binary passed to `llvm-cov export`.
    LlvmCovExport,
    /// Built production target test binary.
    ProductionTest,
}

impl fmt::Display for BinaryRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match *self {
            Self::CompiledTest => "compiled test binary",
            Self::CoverageClient => "instrumented binary for coverage client",
            Self::ExternalTest => "built external test binary",
            Self::LlvmCovExport => "instrumented binary for llvm-cov export",
            Self::ProductionTest => "built production test binary",
        })
    }
}

/// Kind of `cargo test --no-run` build that failed.
#[derive(Clone, Debug, Eq, PartialEq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared across crate-internal coverage error handling without exposing publicly"
)]
pub(crate) enum TestBuildKind {
    /// Coverage-instrumented build using a nightly LLVM toolchain.
    Instrumented,
    /// Coverage-instrumented build whose nightly toolchain is older than workspace MSRV.
    InstrumentedMsrvMismatch(String),
    /// Plain aggregate test build without coverage instrumentation.
    Plain,
}

impl TestBuildKind {
    /// Human-readable phase label for diagnostics.
    const fn label(&self) -> &'static str {
        match *self {
            Self::Instrumented | Self::InstrumentedMsrvMismatch(_) => "instrumented build",
            Self::Plain => "test build",
        }
    }

    /// Render the optional MSRV hint for instrumented builds.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow toolchain string without triggering clippy::ref_patterns"
    )]
    fn msrv_hint(&self) -> String {
        match self {
            Self::InstrumentedMsrvMismatch(toolchain) => format!(
                " (coverage toolchain `{toolchain}` is older than workspace MSRV; set RTI_COVERAGE_TOOLCHAIN to a compatible nightly)"
            ),
            Self::Instrumented | Self::Plain => String::new(),
        }
    }
}

/// Failure building, listing, executing, or attributing isolated coverage or aggregate test runs.
#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared across crate-internal coverage error handling without exposing publicly"
)]
pub(crate) enum CoverageError {
    /// Cargo emitted more than one matching test binary for the selected target.
    #[error("ambiguous test artifact for {target}")]
    AmbiguousTestArtifact {
        /// Cargo target name.
        target: String,
    },
    /// Multiple public owners shared the same canonical test prefix.
    #[error("ambiguous test prefix `{canonical}` shared by multiple public owners")]
    AmbiguousTestPrefix {
        /// Colliding canonical test module prefix.
        canonical: String,
    },
    /// Cargo target resolution or cached artifact validation failed.
    #[error(transparent)]
    Artifacts(#[from] ArtifactsError),
    /// Checkout supervision or input attestation failed.
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    /// Worker thread measuring isolated client coverage panicked.
    #[error("coverage worker panicked")]
    CoverageWorkerPanicked,
    /// Test binary reported the same test name more than once in `--list`.
    #[error("duplicate test name in listing for {target}: {name}")]
    DuplicateTestName {
        /// Duplicated test name.
        name: String,
        /// Cargo target name.
        target: String,
    },
    /// `rustc --print sysroot` returned an empty path.
    #[error("rustc returned an empty sysroot")]
    EmptySysroot,
    /// Cargo artifact record supplied an empty `package_id` string.
    #[error("cargo artifact returned an empty package_id")]
    EmptyPackageId {
        /// Underlying package ID validation error.
        #[source]
        source: PackageIdError,
    },
    /// `rustc --print target-libdir` returned an empty path.
    #[error("rustc returned an empty target-libdir")]
    EmptyTargetLibdir,
    /// Reading filesystem metadata for a cached artifact or timestamp failed.
    #[error("reading metadata for {}", path.display())]
    FileMetadata {
        /// Path inspected.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Reading modification timestamp from filesystem metadata failed.
    #[error("reading mtime for {}", path.display())]
    FileMtime {
        /// Path inspected.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// UTF-8 decoding failed for an owned command output buffer.
    #[error(transparent)]
    FromUtf8(#[from] FromUtf8Error),
    /// Cargo artifact record supplied a non-string `package_id` JSON value.
    #[error("cargo artifact returned a non-string package_id")]
    InvalidArtifactPackageId,
    /// Filesystem or subprocess I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Joining dynamic-library search paths failed.
    #[error(transparent)]
    JoinPaths(#[from] JoinPathsError),
    /// JSON serialization or deserialization failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// `llvm-cov export` exited with a non-zero status.
    #[error("llvm-cov export failed for {}: {diagnostic}", file.display())]
    LlvmCovExportFailed {
        /// Captured `llvm-cov` output.
        diagnostic: String,
        /// Source file exported.
        file: PathBuf,
    },
    /// `llvm-profdata merge` exited with a non-zero status.
    #[error("llvm-profdata merge failed: {diagnostic}")]
    LlvmProfdataMergeFailed {
        /// Captured `llvm-profdata` output.
        diagnostic: String,
    },
    /// Test listing emitted a name that is not a valid `::`-separated Rust path.
    #[error("malformed test name in listing for {target}: {name}")]
    MalformedTestName {
        /// Malformed test name.
        name: String,
        /// Cargo target name.
        target: String,
    },
    /// Cargo compiler-artifact `manifest_path` had no parent directory.
    #[error("manifest_path has no parent")]
    ManifestHasNoParent,
    /// Cargo compiler-artifact record lacked a `manifest_path` string.
    #[error("missing artifact manifest_path")]
    MissingArtifactManifestPath,
    /// Expected compiled test binary was absent from the built binary map.
    #[error("missing {role}")]
    MissingBuiltBinary {
        /// Closed role of the missing binary.
        role: BinaryRole,
    },
    /// Expected cached client coverage metrics were absent after worker completion.
    #[error(
        "missing cached {} client coverage metrics",
        if *public { "public" } else { "private" }
    )]
    MissingCachedClientMetrics {
        /// Whether the missing client entry belonged to a public function.
        public: bool,
    },
    /// `llvm-profdata` or `llvm-cov` was missing from the configured nightly toolchain.
    #[error(
        "missing llvm-tools-preview in {} (install with `rustup component add llvm-tools-preview --toolchain {toolchain}`)",
        bin_dir.display()
    )]
    MissingLlvmTools {
        /// Toolchain `bin` directory searched.
        bin_dir: PathBuf,
        /// Configured nightly toolchain name.
        toolchain: String,
    },
    /// `rustc -vV` output omitted its `host:` line.
    #[error("rustc -vV omitted host triple")]
    MissingRustcHostTriple,
    /// Cargo build emitted no matching test binary for the selected target.
    #[error("Cargo did not emit test binary for {target}")]
    MissingTestBinary {
        /// Cargo target name.
        target: String,
    },
    /// Single test name exceeded the per-subprocess argument byte budget.
    #[error("test name exceeds single-argument batch budget ({bytes} > {max_bytes}): {name}")]
    OversizedTestName {
        /// Byte size of the argument plus NUL terminator.
        bytes: usize,
        /// Configured batch budget in bytes.
        max_bytes: usize,
        /// Oversized test name.
        name: String,
    },
    /// Private client coverage map rejected colliding projected test prefixes.
    #[error(transparent)]
    PrivateClients(#[from] PrivateClientsError),
    /// Proc-macro span collapse mapped a function's coverage regions to a single line outside its span.
    #[error(
        "proc-macro span collapse prevented line/branch coverage attribution for {identity} in {file}:{start_line}-{end_line} (LLVM mapped `{symbol}` to collapsed line {collapsed_line}; upgrade the proc-macro crate such as verin to preserve token spans)"
    )]
    ProcMacroSpanCollapse {
        /// Line number to which LLVM collapsed the function regions.
        collapsed_line: usize,
        /// Inclusive end line of the function span.
        end_line: usize,
        /// Workspace-relative source file.
        file: SourcePath,
        /// Qualified function identity.
        identity: String,
        /// Inclusive start line of the function span.
        start_line: usize,
        /// Mangled or demangled LLVM symbol name.
        symbol: String,
    },
    /// Canonicalizing a `cargo:rerun-if-changed` input path failed.
    #[error("cannot resolve rerun-if-changed input {}", path.display())]
    RerunInputResolve {
        /// Declared rerun-if-changed path.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// `rustc --print target-libdir --print sysroot` exited non-zero.
    #[error("rustc could not report test library directories: {diagnostic}")]
    RustcLibraryDirsFailed {
        /// Captured `rustc` output.
        diagnostic: String,
    },
    /// `rustc --print sysroot` failed for the coverage toolchain.
    #[error("rustc --print sysroot failed for coverage toolchain: {diagnostic}")]
    RustcSysrootFailed {
        /// Captured `rustc` output.
        diagnostic: String,
    },
    /// `rustc -vV` failed for the coverage toolchain.
    #[error("rustc -vV failed for coverage toolchain: {diagnostic}")]
    RustcVersionFailed {
        /// Captured `rustc` output.
        diagnostic: String,
    },
    /// Retrying after evicting stale cached local artifacts still left stale artifacts behind.
    #[error("cached local Cargo artifact could not be refreshed for {package}/{target}")]
    StaleArtifactRefreshFailed {
        /// Cargo package name.
        package: String,
        /// Cargo target name.
        target: String,
    },
    /// Executing exact tests against an instrumented binary exited non-zero.
    #[error("coverage test execution failed ({tests:?}): {diagnostic}")]
    SuiteExecutionFailed {
        /// Captured test output.
        diagnostic: String,
        /// Executed test names.
        tests: Vec<String>,
    },
    /// Executing exact tests against an instrumented binary timed out.
    #[error("coverage test execution timed out after {secs}s ({tests:?}): {diagnostic}")]
    SuiteExecutionTimedOut {
        /// Captured partial test output.
        diagnostic: String,
        /// Idle timeout duration in seconds.
        secs: u64,
        /// Executed test names.
        tests: Vec<String>,
    },
    /// `cargo test --no-run` failed for the selected target.
    #[error(
        "{} failed for {package}/{target}{}: {detail}",
        kind.label(),
        kind.msrv_hint()
    )]
    TestBuildFailed {
        /// Filtered compiler diagnostic output.
        detail: String,
        /// Closed build mode and optional instrumented MSRV metadata.
        kind: TestBuildKind,
        /// Cargo package name.
        package: String,
        /// Cargo target name.
        target: String,
    },
    /// Test binary `--list --format terse` exited non-zero.
    #[error("test listing failed for {target}: {diagnostic}")]
    TestListingFailed {
        /// Captured test binary output.
        diagnostic: String,
        /// Cargo target name.
        target: String,
    },
    /// Empty-filter test listing sentinel exited non-zero.
    #[error("test listing sentinel failed for {target}: {diagnostic}")]
    TestListingSentinelFailed {
        /// Captured test binary output.
        diagnostic: String,
        /// Cargo target name.
        target: String,
    },
    /// Empty-filter test listing sentinel timed out.
    #[error("test listing sentinel timed out after {secs}s for {target}: {diagnostic}")]
    TestListingSentinelTimedOut {
        /// Captured partial output.
        diagnostic: String,
        /// Idle timeout duration in seconds.
        secs: u64,
        /// Cargo target name.
        target: String,
    },
    /// Test binary `--list --format terse` timed out.
    #[error("test listing timed out after {secs}s for {target}: {diagnostic}")]
    TestListingTimedOut {
        /// Captured partial output.
        diagnostic: String,
        /// Idle timeout duration in seconds.
        secs: u64,
        /// Cargo target name.
        target: String,
    },
    /// Test listing emitted a kind other than `test` or `benchmark`.
    #[error("unexpected test listing kind `{kind}` for {target}: {row}")]
    UnexpectedListingKind {
        /// Observed listing kind.
        kind: String,
        /// Full listing line.
        row: String,
        /// Cargo target name.
        target: String,
    },
    /// Test binary wrote unexpected bytes to stdout during the empty-filter sentinel probe.
    #[error("test binary emitted unexpected stdout during startup for {target}: {stdout}")]
    UnexpectedStartupStdout {
        /// Observed stdout text.
        stdout: String,
        /// Cargo target name.
        target: String,
    },
    /// Test listing row lacked its `: <kind>` delimiter.
    #[error("unrecognized test listing row for {target}: {row}")]
    UnrecognizedListingRow {
        /// Full listing line.
        row: String,
        /// Cargo target name.
        target: String,
    },
    /// An unselected sibling module failed to index, preventing uniqueness proof for `canonical`.
    #[error(
        "cannot verify uniqueness of test prefix `{canonical}` because an unselected module failed to index"
    )]
    UnverifiablePrefixUniqueness {
        /// Canonical test module prefix.
        canonical: String,
    },
}

/// Default nightly toolchain providing LLVM branch coverage instrumentation.
const DEFAULT_COVERAGE_TOOLCHAIN: &str = "nightly-2026-12-09";
/// Platform environment variable controlling dynamic library lookup for test executables.
#[cfg(target_os = "macos")]
const DYNAMIC_LIBRARY_PATH: &str = "DYLD_FALLBACK_LIBRARY_PATH";
/// Platform environment variable controlling dynamic library lookup for test executables.
#[cfg(not(target_os = "macos"))]
const DYNAMIC_LIBRARY_PATH: &str = "LD_LIBRARY_PATH";

/// One selected production function queued for isolated coverage measurement.
#[derive(Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling driver module"
)]
pub(crate) struct TargetItem<'item> {
    /// Optional external `[[test]]` unit and property targets declared by the package.
    pub external_targets: ExternalTestTargets,
    /// Workspace-relative source file.
    pub file: &'item SourcePath,
    /// Full source-level identity.
    pub identity: &'item FunctionIdentity,
    /// Owning Cargo package name.
    pub package: &'item PackageName,
    /// Exact UTF-8 source text of `file`.
    pub source: &'item str,
    /// Byte span of the function declaration inside `source`.
    pub span: FunctionSpan,
    /// Attributable public or private client test suites.
    pub suites: &'item OwnerSuites,
    /// Cargo target kind.
    pub target_kind: TargetKind,
    /// Cargo target name.
    pub target_name: &'item TargetName,
}

/// Summary of isolated coverage across all selected functions.
#[derive(Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling driver module"
)]
pub(crate) struct Summary {
    /// Whether every selected function passed independent unit and property coverage.
    pub all_passed: bool,
    /// Per-function typed coverage rows.
    pub rows: Vec<CoverageRow>,
}

/// Resolved nightly LLVM coverage binaries.
struct LlvmTools {
    /// Path to `llvm-cov`.
    cov: PathBuf,
    /// Path to `llvm-profdata`.
    profdata: PathBuf,
    /// Nightly rustup toolchain name.
    toolchain: OsString,
}

/// Default per-test timeout budget (in seconds) for supervised aggregate test batches.
const DEFAULT_TEST_TIMEOUT_SECS: u64 = 60;
/// Maximum wall-clock timeout cap (in seconds) for a single aggregate test batch.
const MAX_BATCH_TIMEOUT_SECS: u64 = 3600;
/// Maximum cumulative byte size of `--exact` test filter arguments per subprocess invocation.
const MAX_ARG_BYTES: usize = 0x0001_0000;

/// Compiled test executable and its runtime environment.
struct InstrumentedBinary {
    /// Exact test names indexed by normalized parent module prefix (`mod::tests::owner`).
    by_prefix: BTreeMap<String, Vec<TestName>>,
    /// Cargo package and build-script runtime environment variables (`CARGO_MANIFEST_DIR`, `CARGO_PKG_*`, `cargo:rustc-env`).
    cargo_env: Vec<(String, String)>,
    /// Dynamic-library search path matching Cargo's test runner.
    library_path: OsString,
    /// Owning package directory used as child working directory and `CARGO_MANIFEST_DIR`.
    package_dir: PathBuf,
    /// Absolute path to the compiled test binary.
    path: PathBuf,
}

/// Function-entry coverage outcome for one selected function span.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FunctionHit {
    /// At least one monomorphization of the function executed.
    Hit,
    /// No monomorphization of the function executed or mapped into the span.
    Missed,
}

impl FunctionHit {
    /// Whether the function executed at least once.
    const fn is_hit(self) -> bool {
        matches!(self, Self::Hit)
    }

    /// Missed function count (`0` when hit, `1` when missed).
    const fn missed(self) -> usize {
        match self {
            Self::Hit => 0,
            Self::Missed => 1,
        }
    }
}

/// Verified coverage counts for one axis (`missed <= total`).
#[verin::model]
#[verin::check(
    MissedExceedsTotal,
    "missed coverage count must not exceed total",
    exec = Self::check_bounds,
    spec = Self::spec_bounds
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AxisCoverage {
    /// Uncovered items observed on this axis.
    missed: usize,
    /// Total items observed on this axis.
    total: usize,
}

verin::verus! {
    impl AxisCoverage {
        /// Specification predicate enforcing `missed <= total`.
        pub open spec fn spec_bounds(missed: usize, total: usize) -> bool {
            vstd::prelude::SpecOrd::spec_le(missed, total)
        }

        /// Enforce `missed <= total`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_bounds(missed: &usize, total: &usize) -> (out: bool)
            ensures
                out == Self::spec_bounds(*missed, *total),
        {
            *missed <= *total
        }

        /// Empty axis with zero observed and zero missed items.
        #[must_use]
        #[expect(
            clippy::option_if_let_else,
            reason = "Verus proof block requires an explicit match arm on Result"
        )]
        fn zero() -> (result: Self)
            ensures
                result.spec_missed() == 0,
                result.spec_total() == 0,
        {
            match Self::try_new(0, 0) {
                Ok(axis) => axis,
                Err(_) => {
                    proof {
                        assert(false);
                    }
                    #[expect(
                        clippy::unreachable,
                        reason = "Verus proves 0 <= 0 so try_new(0, 0) is always Ok"
                    )]
                    {
                        unreachable!()
                    }
                }
            }
        }

        /// Record one observed item (`covered == true` when hit, `false` when missed).
        ///
        /// Both counters saturate independently at `usize::MAX` while preserving `missed <= total`,
        /// so recording a miss at `total == usize::MAX` still increments `missed` whenever `missed < usize::MAX`.
        #[must_use]
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "guarded by explicit < usize::MAX bounds and verified invariant missed <= total"
        )]
        #[expect(
            clippy::option_if_let_else,
            reason = "Verus proof block requires an explicit match arm on Result"
        )]
        fn record(self, covered: bool) -> (result: Self)
            ensures
                vstd::prelude::SpecOrd::spec_le(result.spec_missed(), result.spec_total()),
                result.spec_total() == if self.spec_total() == usize::MAX {
                    usize::MAX
                } else {
                    (self.spec_total() + 1) as usize
                },
                result.spec_missed() == if covered || self.spec_missed() == usize::MAX {
                    self.spec_missed()
                } else {
                    (self.spec_missed() + 1) as usize
                },
        {
            let missed = *self.missed();
            let total = *self.total();
            let next_total = if total == usize::MAX {
                usize::MAX
            } else {
                total + 1
            };
            let next_missed = if covered || missed == usize::MAX {
                missed
            } else {
                missed + 1
            };
            match Self::try_new(next_missed, next_total) {
                Ok(axis) => axis,
                Err(_) => {
                    proof {
                        assert(false);
                    }
                    #[expect(
                        clippy::unreachable,
                        reason = "Verus proves missed <= total implies next_missed <= next_total under independent saturation"
                    )]
                    {
                        unreachable!()
                    }
                }
            }
        }

        /// Whether every observed item on this axis was covered.
        #[must_use]
        const fn is_complete(self) -> (complete: bool)
            ensures
                complete == (self.spec_missed() == 0),
        {
            *self.missed() == 0
        }
    }
}

/// Per-axis coverage counts for one function's source span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metrics {
    /// Branch edges (`2` per branch region).
    pub branches: AxisCoverage,
    /// Function-entry coverage outcome (`total` is always `1` for a selected function).
    pub function: FunctionHit,
    /// Executable lines observed in span.
    pub lines: AxisCoverage,
    /// Code regions observed in span.
    pub regions: AxisCoverage,
}

impl Metrics {
    /// Unobserved metrics for a function span with no mapped execution data (`is_complete() == false`).
    fn unobserved() -> Self {
        let zero = AxisCoverage::zero();
        Self {
            branches: zero,
            function: FunctionHit::Missed,
            lines: zero,
            regions: zero,
        }
    }

    /// Whether the function missed execution with zero mapped lines and regions.
    const fn is_unobserved_empty(self) -> bool {
        !self.function.is_hit() && *self.lines.total() == 0 && *self.regions.total() == 0
    }

    /// Whether every measured axis has zero misses.
    #[inline]
    #[must_use]
    pub const fn is_complete(self) -> bool {
        self.function.is_hit()
            && self.lines.is_complete()
            && self.regions.is_complete()
            && self.branches.is_complete()
    }
}

impl Serialize for Metrics {
    #[inline]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct AxisCounts {
            missed: usize,
            total: usize,
        }

        #[derive(Serialize)]
        struct Wire {
            branches: AxisCounts,
            functions: AxisCounts,
            lines: AxisCounts,
            regions: AxisCounts,
        }

        Wire {
            branches: AxisCounts {
                missed: *self.branches.missed(),
                total: *self.branches.total(),
            },
            functions: AxisCounts {
                missed: self.function.missed(),
                total: 1,
            },
            lines: AxisCounts {
                missed: *self.lines.missed(),
                total: *self.lines.total(),
            },
            regions: AxisCounts {
                missed: *self.regions.missed(),
                total: *self.regions.total(),
            },
        }
        .serialize(serializer)
    }
}

/// Combined unit and property coverage outcome for one public function.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CombinedCoverage {
    /// Merged profile produced LLVM coverage metrics.
    Measured(Metrics),
    /// Neither unit nor property tests matched this function.
    NoMatchingTests,
}

impl CombinedCoverage {
    /// Whether combined unit and property execution covered every axis.
    #[inline]
    #[must_use]
    pub const fn is_covered(self) -> bool {
        match self {
            Self::Measured(metrics) => metrics.is_complete(),
            Self::NoMatchingTests => false,
        }
    }
}

impl Serialize for CombinedCoverage {
    #[inline]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct Wire {
            covered: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            metrics: Option<Metrics>,
            #[serde(skip_serializing_if = "Option::is_none")]
            reason: Option<&'static str>,
        }

        match *self {
            Self::Measured(metrics) => Wire {
                covered: metrics.is_complete(),
                metrics: Some(metrics),
                reason: None,
            },
            Self::NoMatchingTests => Wire {
                covered: false,
                metrics: None,
                reason: Some("no matching unit or property tests found"),
            },
        }
        .serialize(serializer)
    }
}

/// Standalone unit or property suite coverage outcome for one public function.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SuiteCoverage {
    /// Matching tests executed and produced LLVM coverage metrics.
    Measured {
        /// 4-axis LLVM coverage metrics inside the function span.
        metrics: Metrics,
        /// Exact test names executed in this suite.
        tests_run: Vec<TestName>,
    },
    /// No matching tests existed for this suite.
    NoMatchingTests,
}

impl SuiteCoverage {
    /// Whether this suite executed matching tests and covered every axis.
    #[inline]
    #[must_use]
    pub const fn is_covered(&self) -> bool {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow SuiteCoverage fields cleanly without ref patterns"
        )]
        match self {
            Self::Measured {
                metrics,
                tests_run: _tests_run,
            } => metrics.is_complete(),
            Self::NoMatchingTests => false,
        }
    }
}

impl Serialize for SuiteCoverage {
    #[inline]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'suite> {
            covered: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            metrics: Option<Metrics>,
            #[serde(skip_serializing_if = "Option::is_none")]
            reason: Option<&'static str>,
            tests_run: &'suite [TestName],
        }

        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow tests_run slice cleanly from &SuiteCoverage"
        )]
        match self {
            Self::Measured { metrics, tests_run } => Wire {
                covered: metrics.is_complete(),
                metrics: Some(*metrics),
                reason: None,
                tests_run,
            },
            Self::NoMatchingTests => Wire {
                covered: false,
                metrics: None,
                reason: Some("no matching tests found"),
                tests_run: &[],
            },
        }
        .serialize(serializer)
    }
}

/// Per-client coverage outcome for one public client of a private helper.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrivateClientCoverage {
    /// Whether this client's merged unit and property profile covered the helper.
    pub combined_covered: bool,
    /// Whether this client's standalone property suite covered the helper.
    pub property_covered: bool,
    /// Whether this client's standalone unit suite covered the helper.
    pub unit_covered: bool,
}

impl PrivateClientCoverage {
    /// Whether this client's standalone unit and property suites both covered the helper.
    #[inline]
    #[must_use]
    pub const fn covers_both(self) -> bool {
        self.unit_covered && self.property_covered
    }
}

/// Error inserting a client into [`PrivateClients`] when its projected prefix collides.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PrivateClientsError {
    /// Another client already occupies the same projected property test prefix.
    #[error("duplicate private client property prefix `{prefix}`")]
    DuplicatePropertyPrefix {
        /// Colliding canonical property prefix.
        prefix: TestPrefix,
    },
    /// Another client already occupies the same projected unit test prefix.
    #[error("duplicate private client unit prefix `{prefix}`")]
    DuplicateUnitPrefix {
        /// Colliding canonical unit prefix.
        prefix: TestPrefix,
    },
}

/// Unique per-client coverage map enforcing distinct projected unit and property prefixes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PrivateClients {
    /// Entries keyed by cohesive client prefixes; both projected `unit()` and `property()` are unique.
    entries: BTreeMap<ClientPrefixes, PrivateClientCoverage>,
}

impl PrivateClients {
    /// Create an empty private-client coverage map.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// Insert one client's coverage outcome after verifying its projected unit and property prefixes are unique.
    ///
    /// # Errors
    ///
    /// Returns [`PrivateClientsError::DuplicateUnitPrefix`] if another entry projects the same
    /// unit test prefix, or [`PrivateClientsError::DuplicatePropertyPrefix`] if another entry
    /// projects the same property test prefix.
    #[inline]
    pub fn try_insert(
        &mut self,
        prefixes: ClientPrefixes,
        coverage: PrivateClientCoverage,
    ) -> Result<(), PrivateClientsError> {
        if self
            .entries
            .keys()
            .any(|existing| existing.unit() == prefixes.unit())
        {
            return Err(PrivateClientsError::DuplicateUnitPrefix {
                prefix: prefixes.unit().clone(),
            });
        }
        if self
            .entries
            .keys()
            .any(|existing| existing.property() == prefixes.property())
        {
            return Err(PrivateClientsError::DuplicatePropertyPrefix {
                prefix: prefixes.property().clone(),
            });
        }
        let _replaced = self.entries.insert(prefixes, coverage);
        Ok(())
    }

    /// Count how many unique clients covered the private helper in both standalone suites.
    #[inline]
    #[must_use]
    pub fn covering_count(&self) -> usize {
        self.entries
            .values()
            .filter(|client| client.covers_both())
            .count()
    }
}

/// Public standalone or private client-attributed coverage measurements for one function.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CoverageDetail {
    /// Private helper attributed through its public module clients.
    Private {
        /// Unique per-client coverage outcomes enforcing disjoint projected unit and property prefixes.
        clients: PrivateClients,
    },
    /// Public production function measured against standalone unit, property, and combined suites.
    Public {
        /// Merged unit and property coverage metrics.
        combined: CombinedCoverage,
        /// Standalone property suite coverage.
        property: SuiteCoverage,
        /// Standalone unit suite coverage.
        unit: SuiteCoverage,
    },
}

/// Per-function isolated coverage result recorded in a run report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoverageRow {
    /// Public standalone or private client-attributed coverage detail.
    pub detail: CoverageDetail,
    /// Workspace-relative source file containing the function.
    pub file: SourcePath,
    /// Source-level qualified function identity.
    pub function: FunctionIdentity,
    /// Owning Cargo package name.
    pub package: PackageName,
    /// Inclusive 1-based start and end line span of the function.
    pub span_lines: LineSpan,
    /// Owning Cargo target name.
    pub target: TargetName,
}

impl CoverageRow {
    /// Whether this function satisfied its required standalone unit and property coverage.
    #[inline]
    #[must_use]
    pub fn passed(&self) -> bool {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow CoverageDetail fields cleanly without ref patterns"
        )]
        match &self.detail {
            CoverageDetail::Private { clients } => clients
                .entries
                .values()
                .copied()
                .any(PrivateClientCoverage::covers_both),
            CoverageDetail::Public {
                combined: _combined,
                property,
                unit,
            } => unit.is_covered() && property.is_covered(),
        }
    }

    /// Whether combined unit and property execution covered this function.
    #[inline]
    #[must_use]
    pub fn combined_passed(&self) -> bool {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow CoverageDetail fields cleanly without ref patterns"
        )]
        match &self.detail {
            CoverageDetail::Private { clients } => clients
                .entries
                .values()
                .any(|client| client.combined_covered),
            CoverageDetail::Public {
                combined,
                property: _property,
                unit: _unit,
            } => combined.is_covered(),
        }
    }
}

impl Serialize for CoverageRow {
    #[inline]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct PublicWire<'row> {
            file: &'row SourcePath,
            function: &'row FunctionIdentity,
            visibility: &'static str,
            package: &'row PackageName,
            target: &'row TargetName,
            span_lines: [usize; 2],
            passed: bool,
            combined_passed: bool,
            unit: &'row SuiteCoverage,
            property: &'row SuiteCoverage,
            combined: CombinedCoverage,
        }

        #[derive(Serialize)]
        struct PrivateWire<'row> {
            file: &'row SourcePath,
            function: &'row FunctionIdentity,
            visibility: &'static str,
            package: &'row PackageName,
            target: &'row TargetName,
            span_lines: [usize; 2],
            passed: bool,
            combined_passed: bool,
            covering_clients: Vec<&'row TestPrefix>,
            unit_clients: Vec<&'row TestPrefix>,
            property_clients: Vec<&'row TestPrefix>,
            combined_clients: Vec<&'row TestPrefix>,
        }

        let span_lines = [*self.span_lines.start(), *self.span_lines.end()];
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow CoverageDetail fields cleanly without ref patterns"
        )]
        match &self.detail {
            CoverageDetail::Public {
                combined,
                property,
                unit,
            } => PublicWire {
                file: &self.file,
                function: &self.function,
                visibility: "public",
                package: &self.package,
                target: &self.target,
                span_lines,
                passed: self.passed(),
                combined_passed: self.combined_passed(),
                unit,
                property,
                combined: *combined,
            }
            .serialize(serializer),
            CoverageDetail::Private { clients } => {
                let mut covering_clients = Vec::new();
                let mut unit_clients = Vec::new();
                let mut property_clients = Vec::new();
                let mut combined_clients = Vec::new();
                for (prefixes, client) in &clients.entries {
                    if client.unit_covered {
                        unit_clients.push(prefixes.unit());
                    }
                    if client.property_covered {
                        property_clients.push(prefixes.property());
                    }
                    if client.covers_both() {
                        covering_clients.push(prefixes.unit());
                    }
                    if client.combined_covered {
                        combined_clients.push(prefixes.unit());
                    }
                }
                covering_clients.sort_unstable();
                unit_clients.sort_unstable();
                property_clients.sort_unstable();
                combined_clients.sort_unstable();
                PrivateWire {
                    file: &self.file,
                    function: &self.function,
                    visibility: "private",
                    package: &self.package,
                    target: &self.target,
                    span_lines,
                    passed: self.passed(),
                    combined_passed: self.combined_passed(),
                    covering_clients,
                    unit_clients,
                    property_clients,
                    combined_clients,
                }
                .serialize(serializer)
            }
        }
    }
}

/// Failed or timed-out test batch recorded during aggregate test-only verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TestBatchFailure {
    /// Tests in the batch that had not finished before timeout, when the batch timed out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete_tests: Option<Vec<TestName>>,
    /// Captured failure or timeout diagnostic output.
    pub output: String,
    /// Cargo package owning the test binary.
    pub package: PackageName,
    /// Cargo target or external `[[test]]` target name.
    pub target: String,
    /// Number of tests scheduled in the failing batch.
    pub tests: usize,
}

/// Aggregate test-only verification summary recorded in a run report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TestsReport {
    /// Batches that exited non-zero, omitted expected tests, or timed out.
    pub failures: Vec<TestBatchFailure>,
    /// Missing required unit or property suite diagnostics.
    pub missing: Vec<String>,
    /// Total completed property tests across all executed batches.
    pub property_tests: usize,
    /// Total completed unit tests across all executed batches.
    pub unit_tests: usize,
}

impl TestsReport {
    /// Whether every selected owner had matching suites and all test batches passed.
    #[inline]
    #[must_use]
    pub const fn passed(&self) -> bool {
        self.missing.is_empty() && self.failures.is_empty()
    }
}

impl Serialize for TestsReport {
    #[inline]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'report> {
            passed: bool,
            unit_tests: usize,
            property_tests: usize,
            missing: &'report [String],
            failures: &'report [TestBatchFailure],
        }

        Wire {
            passed: self.passed(),
            unit_tests: self.unit_tests,
            property_tests: self.property_tests,
            missing: &self.missing,
            failures: &self.failures,
        }
        .serialize(serializer)
    }
}

/// Extract human-readable compiler diagnostics from a failed `--message-format=json` Cargo build,
/// omitting raw `compiler-artifact` and build-lifecycle JSON lines.
fn build_diagnostic(output: &Output) -> String {
    let mut parts = Vec::new();
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('{')
            && let Ok(record) = serde_json::from_str::<Value>(trimmed)
        {
            if record.get("reason").and_then(Value::as_str) == Some("compiler-message")
                && let Some(rendered) = record.pointer("/message/rendered").and_then(Value::as_str)
            {
                let text = rendered.trim();
                if !text.is_empty() {
                    parts.push(text.to_owned());
                }
            }
            continue;
        }
        parts.push(trimmed.to_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr_trimmed = stderr.trim();
    if !stderr_trimmed.is_empty() {
        parts.push(stderr_trimmed.to_owned());
    }
    if parts.is_empty() {
        diagnostic(output)
    } else {
        parts.join("\n")
    }
}

/// Format child stdout and stderr concisely on command failure.
fn diagnostic(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    format!("{stderr}{stdout}")
}

/// Locate `llvm-profdata` and `llvm-cov` in the configured nightly toolchain.
fn resolve_llvm_tools(root: &Path) -> Result<LlvmTools, CoverageError> {
    let toolchain = env::var_os("RTI_COVERAGE_TOOLCHAIN")
        .unwrap_or_else(|| OsString::from(DEFAULT_COVERAGE_TOOLCHAIN));
    let sysroot_out = Command::new("rustc")
        .current_dir(root)
        .env("RUSTUP_TOOLCHAIN", &toolchain)
        .args(["--print", "sysroot"])
        .output()?;
    if !sysroot_out.status.success() {
        return Err(CoverageError::RustcSysrootFailed {
            diagnostic: diagnostic(&sysroot_out),
        });
    }
    let sysroot_raw = String::from_utf8(sysroot_out.stdout)?;
    let sysroot = sysroot_raw.trim();

    let version_out = Command::new("rustc")
        .current_dir(root)
        .env("RUSTUP_TOOLCHAIN", &toolchain)
        .arg("-vV")
        .output()?;
    if !version_out.status.success() {
        return Err(CoverageError::RustcVersionFailed {
            diagnostic: diagnostic(&version_out),
        });
    }
    let version_text = String::from_utf8(version_out.stdout)?;
    let host = version_text
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::trim)
        .ok_or(CoverageError::MissingRustcHostTriple)?;
    let bin_dir = Path::new(sysroot)
        .join("lib/rustlib")
        .join(host)
        .join("bin");
    let profdata = bin_dir.join("llvm-profdata");
    let cov = bin_dir.join("llvm-cov");
    if !(profdata.is_file() && cov.is_file()) {
        return Err(CoverageError::MissingLlvmTools {
            bin_dir,
            toolchain: toolchain.to_string_lossy().into_owned(),
        });
    }
    Ok(LlvmTools {
        cov,
        profdata,
        toolchain,
    })
}

/// Strip a recognized Cargo `rustc-link-search` kind prefix (`native=`, `dependency=`, etc.).
fn strip_link_search_kind(raw: &str) -> &str {
    for prefix in ["dependency=", "crate=", "native=", "framework=", "all="] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            return rest;
        }
    }
    raw
}

/// Extract target-local native library search paths emitted by `build-script-executed` Cargo records.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the mutation execution harness"
)]
pub(crate) fn build_script_linked_paths(records: &[Value], target_dir: &Path) -> Vec<PathBuf> {
    let Ok(canonical_target) = target_dir.canonicalize() else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for record in records {
        if record.get("reason").and_then(Value::as_str) != Some("build-script-executed") {
            continue;
        }
        let Some(linked) = record.get("linked_paths").and_then(Value::as_array) else {
            continue;
        };
        for entry in linked {
            let Some(raw) = entry.as_str() else {
                continue;
            };
            let trimmed = strip_link_search_kind(raw);
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(canonical) = Path::new(trimmed).canonicalize()
                && canonical.starts_with(&canonical_target)
                && !paths.contains(&canonical)
            {
                paths.push(canonical);
            }
        }
    }
    paths
}

/// Extract `cargo:rustc-env` pairs emitted by `build-script-executed` records for one package ID.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the mutation execution harness"
)]
pub(crate) fn build_script_env(
    records: &[Value],
    package_id: Option<&PackageId>,
) -> Vec<(String, String)> {
    let Some(expected_id) = package_id.map(PackageId::as_inner) else {
        return Vec::new();
    };
    let mut vars = Vec::new();
    for record in records {
        if record.get("reason").and_then(Value::as_str) != Some("build-script-executed")
            || record.get("package_id").and_then(Value::as_str) != Some(expected_id.as_str())
        {
            continue;
        }
        let Some(pairs) = record.get("env").and_then(Value::as_array) else {
            continue;
        };
        for pair in pairs {
            if let Some(items) = pair.as_array()
                && let (Some(key), Some(val)) = (
                    items.first().and_then(Value::as_str),
                    items.get(1).and_then(Value::as_str),
                )
            {
                vars.push((key.to_owned(), val.to_owned()));
            }
        }
    }
    vars
}

/// Extract `CARGO_BIN_EXE_<name>` environment variables for compiled non-test binaries of a package.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the mutation execution harness"
)]
pub(crate) fn bin_exe_env(
    records: &[Value],
    package_id: Option<&PackageId>,
) -> Vec<(String, String)> {
    let Some(expected_id) = package_id.map(PackageId::as_inner) else {
        return Vec::new();
    };
    let mut vars = Vec::new();
    for record in records {
        if record.get("reason").and_then(Value::as_str) != Some("compiler-artifact")
            || record.get("package_id").and_then(Value::as_str) != Some(expected_id.as_str())
            || record.pointer("/profile/test").and_then(Value::as_bool) != Some(false)
        {
            continue;
        }
        let is_bin = record
            .pointer("/target/kind")
            .and_then(Value::as_array)
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"));
        if is_bin
            && let (Some(name), Some(exe)) = (
                record.pointer("/target/name").and_then(Value::as_str),
                record.get("executable").and_then(Value::as_str),
            )
        {
            vars.push((format!("CARGO_BIN_EXE_{name}"), exe.to_owned()));
        }
    }
    vars
}

/// Push SemVer-compliant `CARGO_PKG_VERSION*` environment variables (stripping `+build` metadata).
fn push_semver_env(vars: &mut Vec<(String, String)>, version: &str) {
    vars.push(("CARGO_PKG_VERSION".to_owned(), version.to_owned()));
    let without_build = version.split_once('+').map_or(version, |(head, _)| head);
    let (core_ver, pre) = without_build
        .split_once('-')
        .map_or((without_build, ""), |(base, rest)| (base, rest));
    let mut parts = core_ver.split('.');
    vars.push((
        "CARGO_PKG_VERSION_MAJOR".to_owned(),
        parts.next().unwrap_or_default().to_owned(),
    ));
    vars.push((
        "CARGO_PKG_VERSION_MINOR".to_owned(),
        parts.next().unwrap_or_default().to_owned(),
    ));
    vars.push((
        "CARGO_PKG_VERSION_PATCH".to_owned(),
        parts.next().unwrap_or_default().to_owned(),
    ));
    vars.push(("CARGO_PKG_VERSION_PRE".to_owned(), pre.to_owned()));
}

/// Locate the `[workspace.package]` table from this manifest or the nearest ancestor workspace `Cargo.toml`.
fn workspace_package_table(manifest_path: &Path) -> Option<toml::Table> {
    let mut dir = manifest_path.parent();
    while let Some(current) = dir {
        let candidate = current.join("Cargo.toml");
        if let Ok(raw) = fs::read_to_string(&candidate)
            && let Ok(doc) = toml::from_str::<toml::Value>(&raw)
            && let Some(pkg) = doc
                .get("workspace")
                .and_then(|ws| ws.get("package"))
                .and_then(toml::Value::as_table)
        {
            return Some(pkg.clone());
        }
        dir = current.parent();
    }
    None
}

/// Resolve one manifest `[package]` field, following `{ workspace = true }` into `[workspace.package]`.
fn resolve_manifest_field<'val>(
    pkg: &'val toml::Table,
    workspace_pkg: Option<&'val toml::Table>,
    field: &str,
) -> Option<&'val toml::Value> {
    let entry = pkg.get(field)?;
    if entry
        .as_table()
        .and_then(|tbl| tbl.get("workspace"))
        .and_then(toml::Value::as_bool)
        == Some(true)
    {
        return workspace_pkg?.get(field);
    }
    Some(entry)
}

/// Populate `CARGO_PKG_*` variables directly from a package's `Cargo.toml` when Cargo metadata is absent,
/// resolving `{ workspace = true }` inheritance from the enclosing `[workspace.package]`.
fn push_manifest_pkg_env(vars: &mut Vec<(String, String)>, manifest_path: &Path) {
    let Ok(raw) = fs::read_to_string(manifest_path) else {
        return;
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&raw) else {
        return;
    };
    let Some(pkg) = doc.get("package").and_then(toml::Value::as_table) else {
        return;
    };
    let workspace_pkg = workspace_package_table(manifest_path);
    if let Some(version) =
        resolve_manifest_field(pkg, workspace_pkg.as_ref(), "version").and_then(toml::Value::as_str)
    {
        push_semver_env(vars, version);
    }
    if let Some(authors) = resolve_manifest_field(pkg, workspace_pkg.as_ref(), "authors")
        .and_then(toml::Value::as_array)
    {
        let joined = authors
            .iter()
            .filter_map(toml::Value::as_str)
            .collect::<Vec<_>>()
            .join(":");
        vars.push(("CARGO_PKG_AUTHORS".to_owned(), joined));
    }
    for (field, env_key) in [
        ("description", "CARGO_PKG_DESCRIPTION"),
        ("homepage", "CARGO_PKG_HOMEPAGE"),
        ("repository", "CARGO_PKG_REPOSITORY"),
        ("license", "CARGO_PKG_LICENSE"),
        ("license-file", "CARGO_PKG_LICENSE_FILE"),
        ("readme", "CARGO_PKG_README"),
        ("rust-version", "CARGO_PKG_RUST_VERSION"),
    ] {
        let value = resolve_manifest_field(pkg, workspace_pkg.as_ref(), field)
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        vars.push((env_key.to_owned(), value));
    }
}

/// Build Cargo's standard package runtime environment variables (`CARGO`, `CARGO_MANIFEST_DIR`, `CARGO_PKG_*`).
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the mutation execution harness"
)]
pub(crate) fn package_cargo_env(
    project: Option<&Value>,
    package: &str,
    manifest_path: &Path,
    package_dir: &Path,
) -> Vec<(String, String)> {
    let cargo_bin = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut vars = vec![
        ("CARGO".to_owned(), cargo_bin),
        (
            "CARGO_MANIFEST_DIR".to_owned(),
            package_dir.to_string_lossy().into_owned(),
        ),
        (
            "CARGO_MANIFEST_PATH".to_owned(),
            manifest_path.to_string_lossy().into_owned(),
        ),
        ("CARGO_PKG_NAME".to_owned(), package.to_owned()),
    ];
    let Some(packages) = project
        .and_then(|meta| meta.get("packages"))
        .and_then(Value::as_array)
    else {
        push_manifest_pkg_env(&mut vars, manifest_path);
        return vars;
    };
    let manifest_str = manifest_path.to_str();
    let matched_pkg = packages
        .iter()
        .find(|entry| {
            manifest_str.is_some_and(|manifest| {
                entry.get("manifest_path").and_then(Value::as_str) == Some(manifest)
            })
        })
        .or_else(|| {
            packages
                .iter()
                .find(|entry| entry.get("name").and_then(Value::as_str) == Some(package))
        });
    let Some(pkg) = matched_pkg else {
        push_manifest_pkg_env(&mut vars, manifest_path);
        return vars;
    };
    if let Some(version) = pkg.get("version").and_then(Value::as_str) {
        push_semver_env(&mut vars, version);
    }
    if let Some(authors) = pkg.get("authors").and_then(Value::as_array) {
        let joined = authors
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(":");
        vars.push(("CARGO_PKG_AUTHORS".to_owned(), joined));
    }
    for (field, env_key) in [
        ("description", "CARGO_PKG_DESCRIPTION"),
        ("homepage", "CARGO_PKG_HOMEPAGE"),
        ("repository", "CARGO_PKG_REPOSITORY"),
        ("license", "CARGO_PKG_LICENSE"),
        ("license_file", "CARGO_PKG_LICENSE_FILE"),
        ("readme", "CARGO_PKG_README"),
        ("rust_version", "CARGO_PKG_RUST_VERSION"),
    ] {
        let value = pkg
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        vars.push((env_key.to_owned(), value));
    }
    vars
}

/// Apply Cargo's package/build-script runtime environment and disable inherited capture overrides.
fn apply_test_runtime_env(
    command: &mut Command,
    package_dir: &Path,
    library_path: &OsStr,
    cargo_env: &[(String, String)],
) {
    command
        .current_dir(package_dir)
        .env(DYNAMIC_LIBRARY_PATH, library_path)
        .env("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1")
        .env_remove("RUST_TEST_NOCAPTURE");
    for entry in cargo_env {
        command.env(&entry.0, &entry.1);
    }
}

/// Build-script invocation marker file whose mtime attests a Cargo rerun.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum BuildScriptMarker {
    /// Legacy `<build_dir>/invoked.timestamp`.
    InvokedTimestamp,
    /// Legacy `<build_dir>/output`.
    Output,
    /// Current `<build_dir>/run/invoked.timestamp`.
    RunInvokedTimestamp,
    /// Current `<build_dir>/run/stdout`.
    RunStdout,
}

/// Attested build-script invocation stamp pairing the marker source with its mtime.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct BuildScriptStamp {
    /// Marker file that supplied `mtime_nanos` (`None` only for migrated legacy cache stamps).
    #[serde(default)]
    marker: Option<BuildScriptMarker>,
    /// Modification timestamp (nanoseconds since UNIX epoch) of `marker`.
    mtime_nanos: u128,
}

/// Verified `$OUT_DIR` digest and optional invocation stamp stored in `.rti-verified-artifacts.json`.
#[derive(Debug, Deserialize, Serialize)]
struct VerifiedOutDirEntry {
    /// Relative `$OUT_DIR` file path -> Git blob OID mapping observed when verified.
    files: BTreeMap<String, GitBlobId>,
    /// Build-script invocation marker and mtime observed when verified, if present.
    invoked_stamp: Option<BuildScriptStamp>,
}

/// Per-artifact verified input, manifest, rerun, and output digests stored in `<effective_target>/.rti-verified-artifacts.json`.
#[derive(Debug, Deserialize, Serialize)]
struct VerifiedArtifactEntry {
    /// Verified rustc depfile input path -> Git blob OID mapping observed when built.
    inputs: BTreeMap<String, GitBlobId>,
    /// Verified owning `Cargo.toml` relative path and Git blob OID observed when built.
    manifest: (String, GitBlobId),
    /// Modification timestamp (nanoseconds since UNIX epoch) of the dep-info file.
    mtime_nanos: u128,
    /// Compiled artifact output path -> Git blob OID mapping observed when built.
    #[serde(default)]
    outputs: BTreeMap<String, GitBlobId>,
    /// Verified `cargo:rerun-if-changed` stamps (blob OIDs, symlink targets, or missing markers).
    #[serde(default)]
    rerun: BTreeMap<String, String>,
}

/// Persistent table binding compiled local artifacts and build-script `$OUT_DIR` trees to verified blobs.
#[derive(Debug, Default, Deserialize, Serialize)]
struct VerifiedArtifactCache {
    /// Depfile artifact entries keyed by dep-info file path.
    #[serde(default)]
    entries: BTreeMap<String, VerifiedArtifactEntry>,
    /// Build-script `$OUT_DIR` entries keyed by canonical `$OUT_DIR` path.
    #[serde(default)]
    out_dirs: BTreeMap<PathBuf, VerifiedOutDirEntry>,
}

/// Result of loading `.rti-verified-artifacts.json`.
struct CacheLoad {
    /// Loaded and migrated cache contents (empty when absent or corrupted).
    cache: VerifiedArtifactCache,
    /// Whether an existing cache file was unreadable, malformed JSON, or contained invalid legacy entries.
    corrupted: bool,
    /// Whether migration or cleanup modified the in-memory cache so it should be rewritten.
    dirty: bool,
}

/// Raw on-disk cache container tolerating legacy `entries` schemas while preserving `out_dirs` migration.
#[derive(Default, Deserialize)]
struct RawVerifiedArtifactCache {
    /// Raw depfile or legacy `out_dir:` entries parsed individually.
    #[serde(default)]
    entries: BTreeMap<String, Value>,
    /// Typed build-script `$OUT_DIR` entries.
    #[serde(default)]
    out_dirs: BTreeMap<PathBuf, VerifiedOutDirEntry>,
}

/// Legacy pre-migration `entries["out_dir:..."]` payload.
#[derive(Deserialize)]
struct LegacyOutDirEntry {
    /// File path -> Git blob OID mapping recorded under `inputs`.
    inputs: BTreeMap<String, GitBlobId>,
    /// Legacy invocation mtime (`0` when absent).
    mtime_nanos: u128,
}

/// Load `.rti-verified-artifacts.json` and migrate any legacy `entries["out_dir:..."]` records into `out_dirs`.
fn load_verified_artifact_cache(cache_path: &Path) -> CacheLoad {
    let raw_text = match fs::read_to_string(cache_path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return CacheLoad {
                cache: VerifiedArtifactCache::default(),
                corrupted: false,
                dirty: false,
            };
        }
        Err(_) => {
            return CacheLoad {
                cache: VerifiedArtifactCache::default(),
                corrupted: true,
                dirty: true,
            };
        }
    };
    let Ok(raw) = serde_json::from_str::<RawVerifiedArtifactCache>(&raw_text) else {
        return CacheLoad {
            cache: VerifiedArtifactCache::default(),
            corrupted: true,
            dirty: true,
        };
    };
    let mut cache = VerifiedArtifactCache {
        entries: BTreeMap::new(),
        out_dirs: raw.out_dirs,
    };
    let mut dirty = false;
    let mut corrupted = false;
    for (key, value) in raw.entries {
        if let Some(raw_dir) = key.strip_prefix("out_dir:") {
            dirty = true;
            if let Ok(legacy) = serde_json::from_value::<LegacyOutDirEntry>(value) {
                let dir = PathBuf::from(raw_dir);
                let _existing = cache
                    .out_dirs
                    .entry(dir)
                    .or_insert_with(|| VerifiedOutDirEntry {
                        files: legacy.inputs,
                        invoked_stamp: (legacy.mtime_nanos != 0).then_some(BuildScriptStamp {
                            marker: None,
                            mtime_nanos: legacy.mtime_nanos,
                        }),
                    });
            } else {
                // Malformed legacy out_dir digest must force a clean refresh instead of silent drop.
                corrupted = true;
            }
        } else if let Ok(entry) = serde_json::from_value::<VerifiedArtifactEntry>(value) {
            let _prev = cache.entries.insert(key, entry);
        } else {
            // Incompatible legacy depfile entry is dropped so its artifact refreshes cleanly.
            dirty = true;
        }
    }
    CacheLoad {
        cache,
        corrupted,
        dirty,
    }
}

/// Record `parent/out` if it is a directory, propagating unexpected filesystem errors.
fn push_existing_out_dir(parent: &Path, found: &mut Vec<PathBuf>) -> Result<(), CoverageError> {
    let candidate = parent.join("out");
    let meta = match fs::metadata(&candidate) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(CoverageError::FileMetadata {
                path: candidate,
                source,
            });
        }
    };
    if meta.is_dir() {
        found.push(candidate.canonicalize()?);
    }
    Ok(())
}

/// Discover existing Cargo `.../build/<unit>/out` and `.../build/<pkg>/<hash>/out` directories inside `effective_target`.
fn collect_existing_build_out_dirs(effective_target: &Path) -> Result<Vec<PathBuf>, CoverageError> {
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, u8)> = vec![(effective_target.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(CoverageError::Io(err)),
        };
        for entry_res in entries {
            let entry = entry_res?;
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => return Err(CoverageError::FileMetadata { path, source }),
            };
            if !meta.file_type().is_dir() {
                continue;
            }
            let name = entry.file_name();
            if name == "build" {
                let units = match fs::read_dir(&path) {
                    Ok(units) => units,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(CoverageError::Io(err)),
                };
                for unit_res in units {
                    let unit = unit_res?;
                    let unit_path = unit.path();
                    let unit_meta = match fs::symlink_metadata(&unit_path) {
                        Ok(unit_info) => unit_info,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                        Err(source) => {
                            return Err(CoverageError::FileMetadata {
                                path: unit_path,
                                source,
                            });
                        }
                    };
                    if !unit_meta.file_type().is_dir() {
                        continue;
                    }
                    push_existing_out_dir(&unit_path, &mut found)?;
                    let hashes = match fs::read_dir(&unit_path) {
                        Ok(hashes) => hashes,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                        Err(err) => return Err(CoverageError::Io(err)),
                    };
                    for hash_res in hashes {
                        let hash_dir = hash_res?;
                        if hash_dir.file_name() == "out" {
                            continue;
                        }
                        let hash_path = hash_dir.path();
                        let hash_meta = match fs::symlink_metadata(&hash_path) {
                            Ok(hash_info) => hash_info,
                            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                            Err(source) => {
                                return Err(CoverageError::FileMetadata {
                                    path: hash_path,
                                    source,
                                });
                            }
                        };
                        if hash_meta.file_type().is_dir() {
                            push_existing_out_dir(&hash_path, &mut found)?;
                        }
                    }
                }
            } else if depth < 2 && name != "deps" && name != "incremental" && name != "rti" {
                stack.push((path, depth.wrapping_add(1)));
            } else {
                // Skip deep or non-build subdirectories.
            }
        }
    }
    Ok(found)
}

/// Read the modification timestamp (nanoseconds since UNIX epoch) of `path`.
fn file_mtime_nanos(path: &Path) -> Result<u128, CoverageError> {
    let modified = fs::metadata(path)
        .map_err(|source| CoverageError::FileMetadata {
            path: path.to_path_buf(),
            source,
        })?
        .modified()
        .map_err(|source| CoverageError::FileMtime {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos())
}

/// Read the highest-priority invocation marker and modification time for a build-script `out_dir`.
fn build_script_invoked_stamp(out_dir: &Path) -> Option<BuildScriptStamp> {
    let build_dir = out_dir.parent()?;
    for (marker, candidate) in [
        (
            BuildScriptMarker::RunInvokedTimestamp,
            build_dir.join("run").join("invoked.timestamp"),
        ),
        (
            BuildScriptMarker::InvokedTimestamp,
            build_dir.join("invoked.timestamp"),
        ),
        (
            BuildScriptMarker::RunStdout,
            build_dir.join("run").join("stdout"),
        ),
        (BuildScriptMarker::Output, build_dir.join("output")),
    ] {
        if let Ok(mtime_nanos) = file_mtime_nanos(&candidate) {
            return Some(BuildScriptStamp {
                marker: Some(marker),
                mtime_nanos,
            });
        }
    }
    None
}

/// Whether an observed invocation stamp matches a cached stamp (allowing markerless legacy stamps to match by mtime).
fn out_dir_stamps_match(
    observed: Option<BuildScriptStamp>,
    cached: Option<BuildScriptStamp>,
) -> bool {
    match (observed, cached) {
        (None, None) => true,
        (Some(cur), Some(saved)) => {
            cur.mtime_nanos == saved.mtime_nanos
                && saved
                    .marker
                    .is_none_or(|saved_marker| cur.marker == Some(saved_marker))
        }
        _ => false,
    }
}

/// Pre-build snapshot for one cached build-script `out_dir`.
struct PreOutDirState {
    /// Highest-priority invocation marker and mtime observed before invoking Cargo.
    invoked_stamp: Option<BuildScriptStamp>,
    /// Whether the on-disk files in `out_dir` already disagreed with RTI's cached stamp before Cargo ran.
    tampered_before_build: bool,
}

/// Snapshot pre-build invocation stamps and detect pre-build `$OUT_DIR` tampering
/// for every cached build-script `out_dir` entry.
fn snapshot_cached_out_dir_state(
    root: &Path,
    effective_target: &Path,
) -> Result<BTreeMap<PathBuf, PreOutDirState>, CoverageError> {
    let cache_path = effective_target.join(".rti-verified-artifacts.json");
    let loaded = load_verified_artifact_cache(&cache_path);
    let mut states = BTreeMap::new();
    for (dir, entry) in &loaded.cache.out_dirs {
        let invoked_stamp = build_script_invoked_stamp(dir);
        let tampered_before_build = if dir.is_dir() {
            loaded.corrupted
                || hash_dir_files(root, dir)? != entry.files
                || !out_dir_stamps_match(invoked_stamp, entry.invoked_stamp)
        } else {
            false
        };
        states.insert(
            dir.clone(),
            PreOutDirState {
                invoked_stamp,
                tampered_before_build,
            },
        );
    }
    // Any pre-existing build-script `$OUT_DIR` on disk that is absent from `cache.out_dirs`
    // (for example after a mixed-version overwrite or corrupt cache) cannot be trusted.
    for dir in collect_existing_build_out_dirs(effective_target)? {
        if states.contains_key(&dir) {
            continue;
        }
        let invoked_stamp = build_script_invoked_stamp(&dir);
        if loaded.corrupted || invoked_stamp.is_some() || !hash_dir_files(root, &dir)?.is_empty() {
            states.insert(
                dir,
                PreOutDirState {
                    invoked_stamp,
                    tampered_before_build: true,
                },
            );
        }
    }
    Ok(states)
}

/// Hash every regular file inside `dir` keyed by its path relative to `dir` using one batched Git call.
fn hash_dir_files(root: &Path, dir: &Path) -> Result<BTreeMap<String, GitBlobId>, CoverageError> {
    let mut files = Vec::new();
    let mut rels = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(CoverageError::Io(err)),
        };
        for entry_res in entries {
            let entry = entry_res?;
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => return Err(CoverageError::FileMetadata { path, source }),
            };
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if !meta.file_type().is_symlink() {
                let rel = path
                    .strip_prefix(dir)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();
                files.push(path);
                rels.push(rel);
            } else {
                // Skip symlinks inside generated output dirs.
            }
        }
    }
    let oids = hash_files(root, &files)?;
    Ok(rels.into_iter().zip(oids).collect())
}

/// Queue every build-script metadata, output, and invocation-marker artifact under `out_dir`'s parent for eviction.
fn push_stale_out_dir_artifacts(out_dir: &Path, canonical_target: &Path, stale: &mut Vec<PathBuf>) {
    let Some(build_dir) = out_dir.parent() else {
        return;
    };
    push_stale_tree(&build_dir.join("fingerprint"), canonical_target, stale);
    push_stale_tree(&build_dir.join("run"), canonical_target, stale);
    push_stale_tree(out_dir, canonical_target, stale);
    for legacy_file in ["output", "invoked.timestamp"] {
        let path = build_dir.join(legacy_file);
        if let Ok(canon) = path.canonicalize()
            && canon.starts_with(canonical_target)
        {
            stale.push(canon);
        }
    }
}

/// Append all files inside `dir` (within `canonical_target`) into `stale` for cache invalidation.
fn push_stale_tree(dir: &Path, canonical_target: &Path, stale: &mut Vec<PathBuf>) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if let Ok(canon) = path.canonicalize()
                && canon.starts_with(canonical_target)
            {
                stale.push(canon);
            } else {
                // Never delete paths outside the Cargo target directory.
            }
        }
    }
}

/// Mark one local artifact, its companion outputs, and any Cargo per-unit fingerprint files stale.
fn push_stale_local_artifact(
    local: &artifacts::LocalArtifact,
    canonical_target: &Path,
    stale: &mut Vec<PathBuf>,
) {
    let depfile_path = local.depfile.path();
    if let Ok(canon) = depfile_path.canonicalize()
        && canon.starts_with(canonical_target)
    {
        stale.push(canon);
    }
    if let Some(parent) = depfile_path.parent()
        && parent.file_name().is_some_and(|name| name == "out")
        && let Some(unit_dir) = parent.parent()
    {
        push_stale_tree(&unit_dir.join("fingerprint"), canonical_target, stale);
    }
    for file in local.filenames.iter().chain(&local.extra_outputs) {
        if let Ok(canon) = file.canonicalize()
            && canon.starts_with(canonical_target)
        {
            stale.push(canon);
        }
    }
}

/// Attest every declared `cargo:rerun-if-changed` entry against the captured Git tree or batch-hash
/// allowed external paths (`$OUT_DIR`, `.git`, outside checkout) into a deterministic input map.
fn collect_rerun_blobs(
    checkout: &Checkout,
    canonical_checkout: &Path,
    git_dir: &Path,
    allowed_out_dirs: &[PathBuf],
    rerun_inputs: &[PathBuf],
) -> Result<BTreeMap<String, String>, CoverageError> {
    let root = checkout.root();
    let mut blobs = BTreeMap::new();
    let mut ext_rerun_paths = Vec::new();
    for rerun_path in rerun_inputs {
        let Ok(link_meta) = fs::symlink_metadata(rerun_path) else {
            let _missing_prev = blobs.insert(
                format!("rerun-missing:{}", rerun_path.display()),
                String::from("missing"),
            );
            continue;
        };
        if link_meta.file_type().is_symlink() {
            let resolved_link = rerun_path
                .parent()
                .and_then(|parent| parent.canonicalize().ok())
                .zip(rerun_path.file_name())
                .map_or_else(|| rerun_path.clone(), |(parent, name)| parent.join(name));
            let link_in_working_tree = resolved_link.starts_with(canonical_checkout)
                && !resolved_link.starts_with(git_dir)
                && !allowed_out_dirs
                    .iter()
                    .any(|dir| resolved_link.starts_with(dir));
            if link_in_working_tree {
                let (rel_link, link_target) =
                    validate_checkout_symlink(root, checkout.tree(), rerun_path)?;
                let _link_prev = blobs.insert(format!("rerun-link:{rel_link}"), link_target);
            } else if let Ok(target) = fs::read_link(rerun_path) {
                let _ext_link_prev = blobs.insert(
                    format!("rerun-ext-link:{}", resolved_link.display()),
                    target.to_string_lossy().into_owned(),
                );
            } else {
                // Unreadable external symlink target falls through to metadata resolution below.
            }
            let Ok(target_meta) = fs::metadata(rerun_path) else {
                // Dangling symlink already attested via `validate_checkout_symlink` / `rerun-ext-link`.
                continue;
            };
            if target_meta.is_dir() {
                // Directory symlinks are walked separately; the link entry itself is already attested.
                continue;
            }
        }
        let canon =
            rerun_path
                .canonicalize()
                .map_err(|source| CoverageError::RerunInputResolve {
                    path: rerun_path.clone(),
                    source,
                })?;
        let allow_external_hash = allowed_out_dirs.iter().any(|dir| canon.starts_with(dir))
            || canon.starts_with(git_dir)
            || !canon.starts_with(canonical_checkout);
        if allow_external_hash {
            ext_rerun_paths.push(canon);
        } else {
            let (rel, oid) = validate_checkout_file(root, checkout.tree(), rerun_path)?;
            let _tree_prev = blobs.insert(format!("rerun:{rel}"), oid.into_inner());
        }
    }
    if !ext_rerun_paths.is_empty() {
        let oids = hash_files(root, &ext_rerun_paths)?;
        for (canon, oid) in ext_rerun_paths.into_iter().zip(oids) {
            let _ext_prev =
                blobs.insert(format!("rerun-ext:{}", canon.display()), oid.into_inner());
        }
    }
    Ok(blobs)
}

/// Whether a build script proved it re-executed between pre-build and post-build snapshots.
///
/// Switching to a different fallback marker (for example after deleting `invoked.timestamp`)
/// never counts as a rerun.
fn out_dir_producer_reran(
    pre_stamp: Option<BuildScriptStamp>,
    cur_stamp: Option<BuildScriptStamp>,
) -> bool {
    match (pre_stamp, cur_stamp) {
        (Some(prev), Some(cur)) => {
            prev.marker.is_some()
                && prev.marker == cur.marker
                && prev.mtime_nanos != cur.mtime_nanos
        }
        (None, Some(cur)) => cur.marker.is_some(),
        (_, None) => false,
    }
}

/// Validate all local Cargo artifacts against `checkout.tree()` and `$OUT_DIR`, returning any
/// cached (`fresh: true`) artifact files whose on-disk inputs or outputs no longer match RTI's verified stamp.
#[expect(
    clippy::too_many_lines,
    reason = "validates build-script OUT_DIR integrity, rerun inputs, and per-artifact input/output stamps atomically"
)]
fn validate_local_artifacts(
    checkout: &Checkout,
    effective_target: &Path,
    records: &[Value],
    pre_out_states: &BTreeMap<PathBuf, PreOutDirState>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), CoverageError> {
    let root = checkout.root();
    let canonical_checkout = root.canonicalize()?;
    let git_dir = canonical_checkout.join(".git");
    let canonical_target = effective_target.canonicalize()?;
    let locals = artifacts::local_artifacts(root, records)?;
    let mut present_locals = Vec::with_capacity(locals.len());
    let mut missing_stale = Vec::new();
    let mut any_missing = false;
    for local in &locals {
        if let Some((depfile, rule_target)) = local.depfile.present() {
            present_locals.push((local, depfile, rule_target));
        } else {
            any_missing = true;
            push_stale_local_artifact(local, &canonical_target, &mut missing_stale);
        }
    }
    if any_missing {
        return Ok((Vec::new(), missing_stale));
    }
    validate_cached_targets(root, records)?;
    let allowed_out_dirs = artifacts::build_script_out_dirs(root, effective_target, records)?;
    let rerun_inputs = artifacts::build_script_rerun_inputs(root, effective_target, records)?;
    let extra_rerun_blobs = collect_rerun_blobs(
        checkout,
        &canonical_checkout,
        &git_dir,
        &allowed_out_dirs,
        &rerun_inputs,
    )?;
    let cache_path = effective_target.join(".rti-verified-artifacts.json");
    let loaded = load_verified_artifact_cache(&cache_path);
    let cache_corrupted = loaded.corrupted;
    let mut cache = loaded.cache;
    let mut cache_updated = loaded.dirty;
    let mut stale = Vec::new();

    // Verify that generated `$OUT_DIR` files were produced by an attested build-script run and
    // have not been tampered with before or after their producer ran.
    let any_fresh_build_script = locals.iter().any(|local| {
        local.freshness == artifacts::ArtifactFreshness::Cached
            && local.filenames.iter().any(|path| {
                path.file_stem().is_some_and(|stem| {
                    stem == "build-script-build" || stem == "build_script_build"
                })
            })
    });
    let mut tampered_out_dir = false;
    for out_dir in &allowed_out_dirs {
        let cur_stamp = build_script_invoked_stamp(out_dir);
        let cur_files = hash_dir_files(root, out_dir)?;
        let pre_state = pre_out_states.get(out_dir);
        let pre_tampered = pre_state.is_some_and(|state| state.tampered_before_build);
        if let Some(entry) = cache.out_dirs.get(out_dir) {
            let producer_reran = pre_state
                .is_some_and(|state| out_dir_producer_reran(state.invoked_stamp, cur_stamp));
            if cache_corrupted
                || pre_tampered
                || (!producer_reran
                    && (!out_dir_stamps_match(cur_stamp, entry.invoked_stamp)
                        || entry.files != cur_files))
            {
                tampered_out_dir = true;
                push_stale_out_dir_artifacts(out_dir, &canonical_target, &mut stale);
                let _evicted = cache.out_dirs.remove(out_dir);
                cache_updated = true;
            } else if producer_reran || (entry.invoked_stamp != cur_stamp) {
                cache.out_dirs.insert(
                    out_dir.clone(),
                    VerifiedOutDirEntry {
                        files: cur_files,
                        invoked_stamp: cur_stamp,
                    },
                );
                cache_updated = true;
            } else {
                // Producer did not rerun and OUT_DIR contents still match the verified stamp.
            }
        } else if cache_corrupted || pre_tampered || any_fresh_build_script {
            tampered_out_dir = true;
            push_stale_out_dir_artifacts(out_dir, &canonical_target, &mut stale);
        } else {
            cache.out_dirs.insert(
                out_dir.clone(),
                VerifiedOutDirEntry {
                    files: cur_files,
                    invoked_stamp: cur_stamp,
                },
            );
            cache_updated = true;
        }
    }

    for (local, depfile, rule_target) in present_locals {
        if tampered_out_dir {
            push_stale_local_artifact(local, &canonical_target, &mut stale);
            continue;
        }
        let inputs = validate_rustc_inputs_with_out_dirs(
            root,
            checkout.tree(),
            depfile,
            rule_target,
            &allowed_out_dirs,
        )?;
        let manifest = validate_checkout_file(root, checkout.tree(), &local.manifest_path)?;
        let mut outputs = BTreeMap::new();
        for file in local.filenames.iter().chain(&local.extra_outputs) {
            if file.is_file() {
                let oid = hash_file(root, file)?;
                let _out_prev = outputs.insert(file.to_string_lossy().into_owned(), oid);
            }
        }
        let mtime_nanos = file_mtime_nanos(depfile)?;
        let key = depfile.to_string_lossy().into_owned();
        if local.freshness == artifacts::ArtifactFreshness::Cached {
            let matched = cache.entries.get(&key).is_some_and(|entry| {
                entry.mtime_nanos == mtime_nanos
                    && entry.inputs == inputs
                    && entry.manifest == manifest
                    && entry.rerun == extra_rerun_blobs
                    && entry.outputs == outputs
            });
            if !matched {
                push_stale_local_artifact(local, &canonical_target, &mut stale);
            }
        } else {
            cache.entries.insert(
                key,
                VerifiedArtifactEntry {
                    inputs,
                    manifest,
                    mtime_nanos,
                    outputs,
                    rerun: extra_rerun_blobs.clone(),
                },
            );
            cache_updated = true;
        }
    }
    // Always persist newly verified non-fresh entries so a retry of stale siblings keeps their stamps.
    if (cache_updated || stale.is_empty())
        && let Ok(encoded) = serde_json::to_vec(&cache)
    {
        let _written = fs::write(&cache_path, encoded);
    }
    Ok((allowed_out_dirs, stale))
}

/// Build the dynamic-library search path for a compiled test executable.
fn dynamic_library_path(
    root: &Path,
    binary: &Path,
    toolchain: Option<&OsStr>,
    extra_linked_paths: &[PathBuf],
) -> Result<OsString, CoverageError> {
    let mut command = Command::new("rustc");
    command
        .current_dir(root)
        .args(["--print", "target-libdir", "--print", "sysroot"]);
    if let Some(channel) = toolchain {
        command.env("RUSTUP_TOOLCHAIN", channel);
    }
    let output = command.output()?;
    if !output.status.success() {
        return Err(CoverageError::RustcLibraryDirsFailed {
            diagnostic: diagnostic(&output),
        });
    }
    let text = String::from_utf8(output.stdout)?;
    let mut lines = text.lines();
    let target_libdir = lines
        .next()
        .filter(|line| !line.is_empty())
        .ok_or(CoverageError::EmptyTargetLibdir)?;
    let sysroot = lines
        .next()
        .filter(|line| !line.is_empty())
        .ok_or(CoverageError::EmptySysroot)?;
    let mut paths = Vec::new();
    if let Some(deps) = binary.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        paths.push(deps.to_path_buf());
        if let Some(profile_dir) = deps.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            paths.push(profile_dir.to_path_buf());
        }
    }
    paths.extend(extra_linked_paths.iter().cloned());
    paths.push(PathBuf::from(target_libdir));
    paths.push(Path::new(sysroot).join("lib"));
    if let Some(existing) = env::var_os(DYNAMIC_LIBRARY_PATH) {
        paths.extend(env::split_paths(&existing));
    }
    Ok(env::join_paths(paths)?)
}

/// Index exact test names by normalized parent module prefix for O(1) suite lookup.
fn index_tests_by_prefix(tests: &BTreeSet<TestName>) -> BTreeMap<String, Vec<TestName>> {
    let mut by_prefix: BTreeMap<String, Vec<TestName>> = BTreeMap::new();
    for name in tests {
        if let Some(parent) = name.normalized_parent() {
            by_prefix.entry(parent).or_default().push(name.clone());
        }
    }
    by_prefix
}

/// List all test names inside a compiled test executable under bounded checkout supervision.
fn list_instrumented_tests(
    checkout: &Checkout,
    binary_path: &Path,
    package_dir: &Path,
    library_path: &OsStr,
    cargo_env: &[(String, String)],
    target_name: &str,
) -> Result<BTreeSet<TestName>, CoverageError> {
    let budget = batch_budget(1);
    let mut sentinel = Command::new(binary_path);
    apply_test_runtime_env(&mut sentinel, package_dir, library_path, cargo_env);
    sentinel
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .args(["--list", "--format", "terse", "--exact", "::"]);
    let sentinel_out = match checkout.run_with_timeout(&mut sentinel, budget)? {
        TimedOutput::Exited(output) => output,
        TimedOutput::TimedOut(output) => {
            return Err(CoverageError::TestListingSentinelTimedOut {
                diagnostic: diagnostic(&output),
                secs: budget.idle().as_secs(),
                target: target_name.to_owned(),
            });
        }
    };
    if !sentinel_out.status.success() {
        return Err(CoverageError::TestListingSentinelFailed {
            diagnostic: diagnostic(&sentinel_out),
            target: target_name.to_owned(),
        });
    }
    if !sentinel_out.stdout.is_empty() {
        return Err(CoverageError::UnexpectedStartupStdout {
            stdout: String::from_utf8_lossy(&sentinel_out.stdout).into_owned(),
            target: target_name.to_owned(),
        });
    }

    let mut command = Command::new(binary_path);
    apply_test_runtime_env(&mut command, package_dir, library_path, cargo_env);
    command
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .args(["--list", "--format", "terse"]);
    let list_out = match checkout.run_with_timeout(&mut command, budget)? {
        TimedOutput::Exited(output) => output,
        TimedOutput::TimedOut(output) => {
            return Err(CoverageError::TestListingTimedOut {
                diagnostic: diagnostic(&output),
                secs: budget.idle().as_secs(),
                target: target_name.to_owned(),
            });
        }
    };
    if !list_out.status.success() {
        return Err(CoverageError::TestListingFailed {
            diagnostic: diagnostic(&list_out),
            target: target_name.to_owned(),
        });
    }
    let mut tests = BTreeSet::new();
    for row in String::from_utf8(list_out.stdout)?.lines() {
        let (name, kind) =
            row.rsplit_once(": ")
                .ok_or_else(|| CoverageError::UnrecognizedListingRow {
                    row: row.to_owned(),
                    target: target_name.to_owned(),
                })?;
        let test_name = TestName::try_new(name.to_owned()).map_err(|_err| {
            CoverageError::MalformedTestName {
                name: name.to_owned(),
                target: target_name.to_owned(),
            }
        })?;
        match kind {
            "test" => {
                if !tests.insert(test_name) {
                    return Err(CoverageError::DuplicateTestName {
                        name: name.to_owned(),
                        target: target_name.to_owned(),
                    });
                }
            }
            "benchmark" => {}
            other => {
                return Err(CoverageError::UnexpectedListingKind {
                    kind: other.to_owned(),
                    row: row.to_owned(),
                    target: target_name.to_owned(),
                });
            }
        }
    }
    Ok(tests)
}

/// Which Cargo test target produces an instrumented executable.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum BinarySpec<'spec> {
    /// Standalone external `[[test]]` binary (`unit` or `property`).
    ExternalTest(ExternalTestTarget),
    /// Library or binary target's built-in unit test harness (`--lib` or `--bin`).
    Production(TargetKind, &'spec TargetName),
}

/// Execute one `cargo test --no-run --locked` build pinned to `effective_target` and return JSON records.
fn run_cargo_test_build(
    checkout: &Checkout,
    effective_target: &Path,
    instrumentation: Option<&LlvmTools>,
    package: &PackageName,
    spec: BinarySpec<'_>,
) -> Result<(Vec<Value>, String, &'static str), CoverageError> {
    let root = checkout.root();
    let mut command = Command::new("cargo");
    command
        .current_dir(root)
        .env("CARGO_TARGET_DIR", effective_target)
        .env("CARGO_BUILD_BUILD_DIR", effective_target)
        .args([
            "test",
            "--no-run",
            "--locked",
            "--all-features",
            "--message-format=json-render-diagnostics",
            "--package",
            package.as_inner(),
        ]);
    if let Some(tools) = instrumentation {
        command
            .env("RUSTUP_TOOLCHAIN", &tools.toolchain)
            .env("LLVM_PROFILE_FILE", "/dev/null")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env(
                "RUSTFLAGS",
                "-C instrument-coverage -Z coverage-options=branch",
            );
    }
    let (target_name, expected_kind) = match spec {
        BinarySpec::ExternalTest(ext_target) => {
            let test_name = ext_target.cargo_test_name();
            command.args(["--test", test_name]);
            (test_name, "test")
        }
        BinarySpec::Production(TargetKind::Bin, name) => {
            command.args(["--bin", name.as_inner()]);
            (name.as_inner().as_str(), TargetKind::Bin.as_str())
        }
        BinarySpec::Production(kind, name) => {
            command.arg("--lib");
            (name.as_inner().as_str(), kind.as_str())
        }
    };
    let output = checkout.run(&mut command, &[])?;
    if !output.status.success() {
        let detail = build_diagnostic(&output);
        let kind = instrumentation.map_or(TestBuildKind::Plain, |tools| {
            if detail.contains("rust-version") || detail.contains("requires rustc") {
                TestBuildKind::InstrumentedMsrvMismatch(
                    tools.toolchain.to_string_lossy().into_owned(),
                )
            } else {
                TestBuildKind::Instrumented
            }
        });
        return Err(CoverageError::TestBuildFailed {
            detail,
            kind,
            package: package.as_inner().to_owned(),
            target: target_name.to_owned(),
        });
    }
    let stdout = String::from_utf8(output.stdout)?;
    let records: Vec<Value> = stdout
        .lines()
        .filter(|row| row.starts_with('{'))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    Ok((records, target_name.to_owned(), expected_kind))
}

/// Compile one Cargo test target, optionally with LLVM source-based branch coverage enabled.
fn build_test_binary(
    checkout: &Checkout,
    effective_target: &Path,
    project: Option<&Value>,
    instrumentation: Option<&LlvmTools>,
    package: &PackageName,
    spec: BinarySpec<'_>,
) -> Result<InstrumentedBinary, CoverageError> {
    let root = checkout.root();
    let pre_out_states = snapshot_cached_out_dir_state(root, effective_target)?;
    let (mut records, target_name, expected_kind) =
        run_cargo_test_build(checkout, effective_target, instrumentation, package, spec)?;
    let (mut allowed_out_dirs, stale) =
        validate_local_artifacts(checkout, effective_target, &records, &pre_out_states)?;
    if !stale.is_empty() {
        for path in stale {
            let _removed = fs::remove_file(path);
        }
        let retry_pre_states = snapshot_cached_out_dir_state(root, effective_target)?;
        let (rebuilt, _, _) =
            run_cargo_test_build(checkout, effective_target, instrumentation, package, spec)?;
        records = rebuilt;
        let (rebuilt_out_dirs, remaining_stale) =
            validate_local_artifacts(checkout, effective_target, &records, &retry_pre_states)?;
        if !remaining_stale.is_empty() {
            return Err(CoverageError::StaleArtifactRefreshFailed {
                package: package.as_inner().to_owned(),
                target: target_name,
            });
        }
        allowed_out_dirs = rebuilt_out_dirs;
    }
    let mut artifacts = records.iter().filter_map(|record| {
        (record.get("reason").and_then(Value::as_str) == Some("compiler-artifact")
            && record.pointer("/profile/test").and_then(Value::as_bool) == Some(true)
            && record.pointer("/target/name").and_then(Value::as_str) == Some(target_name.as_str())
            && record
                .pointer("/target/kind")
                .and_then(Value::as_array)
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == expected_kind)))
        .then(|| {
            record
                .get("executable")
                .and_then(Value::as_str)
                .map(|executable| (record, executable))
        })
        .flatten()
    });
    let (artifact, executable) =
        artifacts
            .next()
            .ok_or_else(|| CoverageError::MissingTestBinary {
                target: target_name.clone(),
            })?;
    if artifacts.next().is_some() {
        return Err(CoverageError::AmbiguousTestArtifact {
            target: target_name,
        });
    }
    let path = PathBuf::from(executable);
    let _verified = validate_rustc_inputs_with_out_dirs(
        root,
        checkout.tree(),
        &path.with_added_extension("d"),
        &path,
        &allowed_out_dirs,
    )?;
    let manifest_path = Path::new(
        artifact
            .get("manifest_path")
            .and_then(Value::as_str)
            .ok_or(CoverageError::MissingArtifactManifestPath)?,
    );
    let package_dir = manifest_path
        .parent()
        .ok_or(CoverageError::ManifestHasNoParent)?
        .to_owned();
    let pkg_id = parse_optional_package_id(artifact).map_err(|err| match err {
        ArtifactPackageIdError::Invalid(source) => CoverageError::EmptyPackageId { source },
        ArtifactPackageIdError::NonString => CoverageError::InvalidArtifactPackageId,
    })?;
    let mut cargo_env = package_cargo_env(project, package.as_inner(), manifest_path, &package_dir);
    cargo_env.extend(build_script_env(&records, pkg_id.as_ref()));
    cargo_env.extend(bin_exe_env(&records, pkg_id.as_ref()));
    let linked_paths = build_script_linked_paths(&records, effective_target);
    let library_path = dynamic_library_path(
        root,
        &path,
        instrumentation.map(|tools| tools.toolchain.as_os_str()),
        &linked_paths,
    )?;
    let tests = list_instrumented_tests(
        checkout,
        &path,
        &package_dir,
        &library_path,
        &cargo_env,
        &target_name,
    )?;
    let by_prefix = index_tests_by_prefix(&tests);
    Ok(InstrumentedBinary {
        by_prefix,
        cargo_env,
        library_path,
        package_dir,
        path,
    })
}

/// Compiled test binary cache key scoped by package name and target spec.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct BinaryKey<'item> {
    /// Owning Cargo package name.
    package: &'item PackageName,
    /// Production or external `[[test]]` target spec.
    spec: BinarySpec<'item>,
}

/// Build every distinct production and external `[[test]]` binary required by `items`.
fn build_target_binaries<'item>(
    checkout: &Checkout,
    effective_target: &Path,
    project: Option<&Value>,
    instrumentation: Option<&LlvmTools>,
    items: &[TargetItem<'item>],
) -> Result<BTreeMap<BinaryKey<'item>, InstrumentedBinary>, CoverageError> {
    let mut binaries: BTreeMap<BinaryKey<'item>, InstrumentedBinary> = BTreeMap::new();
    for item in items {
        let prod_key = BinaryKey {
            package: item.package,
            spec: BinarySpec::Production(item.target_kind, item.target_name),
        };
        if let Entry::Vacant(entry) = binaries.entry(prod_key) {
            let built = build_test_binary(
                checkout,
                effective_target,
                project,
                instrumentation,
                item.package,
                prod_key.spec,
            )?;
            entry.insert(built);
        }
        for ext_target in [
            item.external_targets.unit(),
            item.external_targets.property(),
        ]
        .into_iter()
        .flatten()
        {
            let ext_key = BinaryKey {
                package: item.package,
                spec: BinarySpec::ExternalTest(ext_target),
            };
            if let Entry::Vacant(entry) = binaries.entry(ext_key) {
                let built = build_test_binary(
                    checkout,
                    effective_target,
                    project,
                    instrumentation,
                    item.package,
                    ext_key.spec,
                )?;
                entry.insert(built);
            }
        }
    }
    Ok(binaries)
}

/// Strip `r#` raw-identifier prefixes from every `::`-separated path segment.
#[expect(
    clippy::redundant_pub_crate,
    reason = "exposed within the crate for unit and property verification"
)]
pub(crate) fn strip_raw_segments(path: &str) -> String {
    path.split("::")
        .map(|segment| segment.strip_prefix("r#").unwrap_or(segment))
        .collect::<Vec<_>>()
        .join("::")
}

/// Verified inclusive 1-based source line span (`1 <= start <= end`).
#[verin::model]
#[verin::check(
    InvalidRange,
    "line span must satisfy 1 <= start <= end",
    exec = Self::check_bounds,
    spec = Self::spec_bounds
)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct LineSpan {
    /// First inclusive 1-based line number.
    start: usize,
    /// Last inclusive 1-based line number.
    end: usize,
}

verin::verus! {
    impl LineSpan {
        /// Specification predicate enforcing `1 <= start <= end`.
        pub open spec fn spec_bounds(start: usize, end: usize) -> bool {
            vstd::prelude::SpecOrd::spec_le(1usize, start)
                && vstd::prelude::SpecOrd::spec_le(start, end)
        }

        /// Enforce `1 <= start <= end`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_bounds(start: &usize, end: &usize) -> (out: bool)
            ensures
                out == Self::spec_bounds(*start, *end),
        {
            *start >= 1 && *start <= *end
        }

        /// Construct a valid inclusive 1-based line span by normalizing `start >= 1` and `end >= start`.
        #[must_use]
        #[expect(
            clippy::option_if_let_else,
            reason = "Verus proof block requires an explicit match arm on Result"
        )]
        fn from_clamped(start: usize, end: usize) -> (result: Self)
            ensures
                vstd::prelude::SpecOrd::spec_le(1usize, result.spec_start()),
                vstd::prelude::SpecOrd::spec_le(result.spec_start(), result.spec_end()),
        {
            let lo = if start == 0 { 1 } else { start };
            let hi = if end < lo { lo } else { end };
            match Self::try_new(lo, hi) {
                Ok(span) => span,
                Err(_) => {
                    proof {
                        assert(false);
                    }
                    #[expect(
                        clippy::unreachable,
                        reason = "Verus proves 1 <= lo <= hi so try_new(lo, hi) is always Ok"
                    )]
                    {
                        unreachable!()
                    }
                }
            }
        }

        /// Whether 1-based `line` lies inside `[start, end]`.
        #[must_use]
        const fn contains_line(self, line: usize) -> (inside: bool)
            ensures
                inside == (vstd::prelude::SpecOrd::spec_le(self.spec_start(), line)
                    && vstd::prelude::SpecOrd::spec_le(line, self.spec_end())),
        {
            *self.start() <= line && line <= *self.end()
        }

        /// Whether a verified LLVM region [`LineSpan`] fits inside `[start, end]`.
        #[must_use]
        const fn contains_region(self, region: Self) -> (inside: bool)
            ensures
                inside == (vstd::prelude::SpecOrd::spec_le(self.spec_start(), region.spec_start())
                    && vstd::prelude::SpecOrd::spec_le(region.spec_end(), self.spec_end())),
        {
            *self.start() <= *region.start() && *region.end() <= *self.end()
        }
    }
}

/// Convert a UTF-8 byte span into a verified inclusive 1-based [`LineSpan`].
#[expect(
    clippy::redundant_pub_crate,
    reason = "exposed within the crate for unit and property verification"
)]
pub(crate) fn span_lines(source: &str, span: FunctionSpan) -> LineSpan {
    let range = span.range();
    let start_prefix = source.get(..range.start).unwrap_or_default();
    let end_offset = range
        .end
        .checked_sub(1)
        .map_or(range.start, |prev| prev.max(range.start));
    let end_prefix = source.get(..end_offset).unwrap_or_default();
    #[expect(
        clippy::disallowed_methods,
        reason = "line counts saturate at usize::MAX"
    )]
    let start_line = start_prefix.matches('\n').count().saturating_add(1);
    #[expect(
        clippy::disallowed_methods,
        reason = "line counts saturate at usize::MAX"
    )]
    let end_line = end_prefix.matches('\n').count().saturating_add(1);
    LineSpan::from_clamped(start_line, end_line)
}

/// Run exact test names against an instrumented binary and write a `.profraw` file.
fn run_suite_profile(
    binary: &InstrumentedBinary,
    tests: &[TestName],
    profraw: &Path,
) -> Result<(), CoverageError> {
    let mut command = Command::new(&binary.path);
    apply_test_runtime_env(
        &mut command,
        &binary.package_dir,
        &binary.library_path,
        &binary.cargo_env,
    );
    command
        .env("LLVM_PROFILE_FILE", profraw)
        .args(["--exact", "--test-threads=1"])
        .args(tests.iter().map(|name| name.as_inner().as_str()));
    if env::var_os("PROPTEST_RNG_SEED").is_none() {
        command.env("PROPTEST_RNG_SEED", "0");
    }
    let budget = batch_budget(tests.len());
    let output = match run_bounded(&mut command, budget)? {
        TimedOutput::Exited(output) => output,
        TimedOutput::TimedOut(output) => {
            return Err(CoverageError::SuiteExecutionTimedOut {
                diagnostic: diagnostic(&output),
                secs: budget.idle().as_secs(),
                tests: tests.iter().map(|name| name.as_inner().clone()).collect(),
            });
        }
    };
    if !output.status.success() {
        return Err(CoverageError::SuiteExecutionFailed {
            diagnostic: diagnostic(&output),
            tests: tests.iter().map(|name| name.as_inner().clone()).collect(),
        });
    }
    Ok(())
}

/// Merge one or more `.profraw` files and export LLVM JSON coverage for `abs_file`.
fn export_profile_json(
    tools: &LlvmTools,
    profraws: &[&Path],
    profdata: &Path,
    binaries: &[&Path],
    abs_file: &Path,
) -> Result<Value, CoverageError> {
    let mut merge = Command::new(&tools.profdata);
    merge.args(["merge", "-sparse"]);
    for raw in profraws {
        merge.arg(raw);
    }
    merge.arg("-o").arg(profdata);
    let merge_out = merge.output()?;
    if !merge_out.status.success() {
        return Err(CoverageError::LlvmProfdataMergeFailed {
            diagnostic: diagnostic(&merge_out),
        });
    }
    let (primary, extras) = binaries
        .split_first()
        .ok_or(CoverageError::MissingBuiltBinary {
            role: BinaryRole::LlvmCovExport,
        })?;
    let mut export = Command::new(&tools.cov);
    export
        .args(["export", "--format=text", "--instr-profile"])
        .arg(profdata)
        .arg(primary);
    for extra in extras {
        export.arg("--object").arg(extra);
    }
    export.arg(abs_file);
    let export_out = export.output()?;
    if !export_out.status.success() {
        return Err(CoverageError::LlvmCovExportFailed {
            diagnostic: diagnostic(&export_out),
            file: abs_file.to_path_buf(),
        });
    }
    Ok(serde_json::from_slice(&export_out.stdout)?)
}

/// Extract an integer coordinate from an LLVM JSON tuple array.
fn tuple_usize(arr: &[Value], index: usize) -> Option<usize> {
    usize::try_from(arr.get(index)?.as_u64()?).ok()
}

/// Extract an execution count from an LLVM JSON tuple array.
fn tuple_u64(arr: &[Value], index: usize) -> Option<u64> {
    arr.get(index)?.as_u64()
}

/// Collected source-level union of function hits, regions, and branches inside one span.
#[derive(Default)]
struct FunctionUnion {
    /// Branch true/false counts keyed by `(line_start, col_start, line_end, col_end)`.
    branches: BTreeMap<(usize, usize, usize, usize), (u64, u64)>,
    /// Sum of function entry counts across all monomorphizations in span.
    function_hits: u64,
    /// Number of monomorphized function entries overlapping the span.
    matched_functions: usize,
    /// Code region counts keyed by `(line_start, col_start, line_end, col_end)`.
    regions: BTreeMap<(usize, usize, usize, usize), u64>,
}

/// Accumulate branch counts from one matched LLVM JSON `function` entry into matched spans.
#[expect(
    clippy::disallowed_methods,
    reason = "LLVM branch counters saturate at u64::MAX"
)]
fn collect_function_branches(
    func: &Value,
    filenames: &[&str],
    target_name: &str,
    spans: &[LineSpan],
    matched: &[bool],
    unions: &mut [FunctionUnion],
) {
    let Some(func_branches) = func.get("branches").and_then(Value::as_array) else {
        return;
    };
    for branch in func_branches {
        let Some(arr) = branch.as_array() else {
            continue;
        };
        let (
            Some(ls),
            Some(cs),
            Some(le),
            Some(ce),
            Some(t_count),
            Some(f_count),
            Some(fid),
            Some(kind),
        ) = (
            tuple_usize(arr, 0),
            tuple_usize(arr, 1),
            tuple_usize(arr, 2),
            tuple_usize(arr, 3),
            tuple_u64(arr, 4),
            tuple_u64(arr, 5),
            tuple_usize(arr, 6),
            tuple_usize(arr, 8),
        )
        else {
            continue;
        };
        if kind != 4 || filenames.get(fid).copied() != Some(target_name) {
            continue;
        }
        let Ok(region_span) = LineSpan::try_new(ls, le) else {
            continue;
        };
        for ((&span, &flag), union) in spans.iter().zip(matched.iter()).zip(unions.iter_mut()) {
            if flag && span.contains_region(region_span) {
                let entry = union.branches.entry((ls, cs, le, ce)).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(t_count);
                entry.1 = entry.1.saturating_add(f_count);
            }
        }
    }
}

/// Accumulate function, region, and branch counts from LLVM JSON `functions` entries in one pass.
#[expect(
    clippy::disallowed_methods,
    reason = "LLVM region and function counters saturate at integer bounds"
)]
fn collect_function_unions(
    data: &Value,
    target_name: &str,
    spans: &[LineSpan],
) -> Vec<FunctionUnion> {
    let mut unions: Vec<FunctionUnion> = repeat_with(FunctionUnion::default)
        .take(spans.len())
        .collect();
    let Some(functions) = data.get("functions").and_then(Value::as_array) else {
        return unions;
    };
    let mut matched = vec![false; spans.len()];
    for func in functions {
        let filenames: Vec<&str> = func
            .get("filenames")
            .and_then(Value::as_array)
            .map_or_default(|list| list.iter().filter_map(Value::as_str).collect());
        matched.fill(false);
        let mut any_matched = false;
        if let Some(func_regions) = func.get("regions").and_then(Value::as_array) {
            for region in func_regions {
                let Some(arr) = region.as_array() else {
                    continue;
                };
                let (Some(ls), Some(cs), Some(le), Some(ce), Some(count), Some(fid), Some(kind)) = (
                    tuple_usize(arr, 0),
                    tuple_usize(arr, 1),
                    tuple_usize(arr, 2),
                    tuple_usize(arr, 3),
                    tuple_u64(arr, 4),
                    tuple_usize(arr, 5),
                    tuple_usize(arr, 7),
                ) else {
                    continue;
                };
                if filenames.get(fid).copied() != Some(target_name) {
                    continue;
                }
                let Ok(region_span) = LineSpan::try_new(ls, le) else {
                    continue;
                };
                for ((&span, flag), union) in
                    spans.iter().zip(matched.iter_mut()).zip(unions.iter_mut())
                {
                    if span.contains_region(region_span) {
                        *flag = true;
                        any_matched = true;
                        if kind == 0 {
                            let entry = union.regions.entry((ls, cs, le, ce)).or_insert(0);
                            *entry = entry.saturating_add(count);
                        }
                    }
                }
            }
        }
        if !any_matched {
            continue;
        }
        let count = func.get("count").and_then(Value::as_u64).unwrap_or(0);
        for (&flag, union) in matched.iter().zip(unions.iter_mut()) {
            if flag {
                union.matched_functions = union.matched_functions.saturating_add(1);
                union.function_hits = union.function_hits.saturating_add(count);
            }
        }
        collect_function_branches(func, &filenames, target_name, spans, &matched, &mut unions);
    }
    unions
}

/// Collect maximum per-line execution counts from LLVM file `segments` for every span in one pass.
fn collect_line_counts(
    data: &Value,
    target_name: &str,
    spans: &[LineSpan],
) -> Vec<BTreeMap<usize, u64>> {
    let mut maps: Vec<BTreeMap<usize, u64>> = vec![BTreeMap::new(); spans.len()];
    let Some(files) = data.get("files").and_then(Value::as_array) else {
        return maps;
    };
    for file_entry in files {
        if file_entry.get("filename").and_then(Value::as_str) != Some(target_name) {
            continue;
        }
        if let Some(segments) = file_entry.get("segments").and_then(Value::as_array) {
            for segment in segments {
                let Some(arr) = segment.as_array() else {
                    continue;
                };
                let (Some(line), Some(count), Some(has_count), Some(is_gap)) = (
                    tuple_usize(arr, 0),
                    tuple_u64(arr, 2),
                    arr.get(3).and_then(Value::as_bool),
                    arr.get(5).and_then(Value::as_bool),
                ) else {
                    continue;
                };
                if !has_count || is_gap {
                    continue;
                }
                for (&span, line_counts) in spans.iter().zip(maps.iter_mut()) {
                    if span.contains_line(line) {
                        let entry = line_counts.entry(line).or_insert(0);
                        if count > *entry {
                            *entry = count;
                        }
                    }
                }
            }
        }
    }
    maps
}

/// Compute source-level-union metrics for every [`LineSpan`] in `abs_file` in one pass.
#[expect(
    clippy::redundant_pub_crate,
    reason = "exposed within the crate for unit and property verification"
)]
pub(crate) fn measure_spans(export: &Value, abs_file: &Path, spans: &[LineSpan]) -> Vec<Metrics> {
    if spans.is_empty() {
        return Vec::new();
    }
    let target_name = abs_file.to_string_lossy();
    let Some(data) = export
        .get("data")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
    else {
        return vec![Metrics::unobserved(); spans.len()];
    };

    let unions = collect_function_unions(data, target_name.as_ref(), spans);
    let line_maps = collect_line_counts(data, target_name.as_ref(), spans);

    unions
        .into_iter()
        .zip(line_maps)
        .map(|(union, line_counts)| {
            let function = if union.matched_functions == 0 || union.function_hits == 0 {
                FunctionHit::Missed
            } else {
                FunctionHit::Hit
            };
            let regions = union
                .regions
                .values()
                .fold(AxisCoverage::zero(), |axis, &count| axis.record(count > 0));
            let lines = line_counts
                .values()
                .fold(AxisCoverage::zero(), |axis, &count| axis.record(count > 0));
            let branches = union
                .branches
                .values()
                .fold(AxisCoverage::zero(), |axis, &(t_count, f_count)| {
                    axis.record(t_count > 0).record(f_count > 0)
                });

            Metrics {
                branches,
                function,
                lines,
                regions,
            }
        })
        .collect()
}

/// Line location where all LLVM regions of a proc-macro-collapsed symbol landed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CollapsedLine {
    /// Positive 1-based source line number.
    Line(NonZeroUsize),
    /// Synthetic/unmapped LLVM line `0` (always outside any 1-based [`LineSpan`]).
    UnmappedZero,
}

impl CollapsedLine {
    /// Decode a raw LLVM line coordinate into a typed collapsed line.
    const fn from_raw(line: usize) -> Self {
        match NonZeroUsize::new(line) {
            Some(nonzero) => Self::Line(nonzero),
            None => Self::UnmappedZero,
        }
    }

    /// Raw numeric line coordinate reported in diagnostics (`0` for unmapped synthetic spans).
    const fn as_usize(self) -> usize {
        match self {
            Self::Line(line) => line.get(),
            Self::UnmappedZero => 0,
        }
    }

    /// Whether this collapsed line lies within the 1-based function span `lines`.
    const fn inside(self, lines: LineSpan) -> bool {
        match self {
            Self::Line(line) => lines.contains_line(line.get()),
            Self::UnmappedZero => false,
        }
    }
}

/// LLVM symbol whose regions collapsed onto a single line in the target file.
struct CollapsedSymbol {
    /// Single line location (1-based or unmapped line `0`) where all mapped regions landed.
    line: CollapsedLine,
    /// Mangled or demangled LLVM function symbol name.
    symbol: String,
}

/// Collect symbols in `abs_file` whose LLVM regions all collapsed onto a single line
/// (typical of proc-macros that emit call-site spans instead of preserving token spans).
fn collect_collapsed_macro_symbols(export: &Value, abs_file: &Path) -> Vec<CollapsedSymbol> {
    let target_name = abs_file.to_string_lossy();
    let Some(functions) = export
        .get("data")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(|data| data.get("functions"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut collapsed = Vec::new();
    for func in functions {
        let Some(name) = func.get("name").and_then(Value::as_str) else {
            continue;
        };
        let filenames: Vec<&str> = func
            .get("filenames")
            .and_then(Value::as_array)
            .map_or_default(|list| list.iter().filter_map(Value::as_str).collect());
        let Some(regions) = func.get("regions").and_then(Value::as_array) else {
            continue;
        };
        let mut single_line: Option<CollapsedLine> = None;
        let mut multi_line = false;
        for region in regions {
            let Some(arr) = region.as_array() else {
                continue;
            };
            let (Some(ls), Some(le), Some(fid)) = (
                tuple_usize(arr, 0),
                tuple_usize(arr, 2),
                tuple_usize(arr, 5),
            ) else {
                continue;
            };
            if filenames.get(fid).copied() != Some(target_name.as_ref()) {
                continue;
            }
            if ls != le {
                multi_line = true;
                break;
            }
            let collapsed_line = CollapsedLine::from_raw(ls);
            if let Some(prev) = single_line {
                if prev != collapsed_line {
                    multi_line = true;
                    break;
                }
            } else {
                single_line = Some(collapsed_line);
            }
        }
        if !multi_line && let Some(line) = single_line {
            collapsed.push(CollapsedSymbol {
                line,
                symbol: name.to_owned(),
            });
        }
    }
    collapsed
}

/// Extract identifier segments from a Rust v0 (`_R...`), legacy (`_ZN...`), or demangled symbol.
fn symbol_identifier_segments(symbol: &str) -> Vec<&str> {
    let bytes = symbol.as_bytes();
    if symbol.starts_with("_ZN") || symbol.starts_with("__ZN") {
        let mut segments = Vec::new();
        let mut idx: usize = if symbol.starts_with("__ZN") { 4 } else { 3 };
        while idx < bytes.len() {
            let mut len: Option<usize> = Some(0);
            while let Some(&digit) = bytes.get(idx).filter(|byte| byte.is_ascii_digit()) {
                len = len
                    .and_then(|acc| acc.checked_mul(10))
                    .and_then(|acc| acc.checked_add(usize::from(digit.wrapping_sub(b'0'))));
                idx = idx.wrapping_add(1);
            }
            if let Some(seg_len) = len.filter(|&val| val > 0)
                && let Some(end) = idx.checked_add(seg_len).filter(|&pos| pos <= bytes.len())
                && let Some(seg) = symbol.get(idx..end)
            {
                segments.push(seg);
                idx = end;
            } else {
                break;
            }
        }
        if segments.last().is_some_and(|seg| {
            seg.len() == 17
                && seg.starts_with('h')
                && seg
                    .as_bytes()
                    .get(1..)
                    .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        }) {
            let _popped = segments.pop();
        }
        return segments;
    }
    if symbol.starts_with("_R") {
        let mut segments = Vec::new();
        let mut idx: usize = 2;
        while idx < bytes.len() {
            let Some(&cur) = bytes.get(idx) else {
                break;
            };
            // Skip v0 disambiguator (`s<base62>_`), backref (`B<base62>_`), and lifetime (`L<base62>_`) tags.
            if matches!(cur, b's' | b'B' | b'L') {
                let mut scan = idx.wrapping_add(1);
                while bytes.get(scan).is_some_and(u8::is_ascii_alphanumeric) {
                    scan = scan.wrapping_add(1);
                }
                if bytes.get(scan) == Some(&b'_') {
                    idx = scan.wrapping_add(1);
                    continue;
                }
            }
            if cur.is_ascii_digit() {
                let mut len: Option<usize> = Some(0);
                while let Some(&digit) = bytes.get(idx).filter(|byte| byte.is_ascii_digit()) {
                    len = len
                        .and_then(|acc| acc.checked_mul(10))
                        .and_then(|acc| acc.checked_add(usize::from(digit.wrapping_sub(b'0'))));
                    idx = idx.wrapping_add(1);
                }
                if let Some(seg_len) = len.filter(|&val| val > 0)
                    && let Some(end) = idx.checked_add(seg_len).filter(|&pos| pos <= bytes.len())
                    && let Some(seg) = symbol.get(idx..end)
                {
                    let first_ok = seg
                        .as_bytes()
                        .first()
                        .is_some_and(|&byte| byte.is_ascii_alphabetic() || byte == b'_');
                    if first_ok {
                        segments.push(seg);
                        idx = end;
                    }
                }
            } else {
                idx = idx.wrapping_add(1);
            }
        }
        return segments;
    }
    symbol
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|seg| !seg.is_empty())
        .collect()
}

/// Split `text` on top-level `::` separators outside `<...>` generic brackets.
fn split_top_level_path(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut depth: usize = 0;
    let mut start: usize = 0;
    let mut idx: usize = 0;
    while idx < bytes.len() {
        match bytes.get(idx).copied() {
            Some(b'<') => depth = depth.wrapping_add(1),
            Some(b'>') => {
                if depth > 0 {
                    depth = depth.wrapping_sub(1);
                }
            }
            Some(b':') if depth == 0 && bytes.get(idx.wrapping_add(1)) == Some(&b':') => {
                if let Some(piece) = text.get(start..idx)
                    && !piece.is_empty()
                {
                    parts.push(piece.trim());
                }
                idx = idx.wrapping_add(2);
                start = idx;
                continue;
            }
            _ => {}
        }
        idx = idx.wrapping_add(1);
    }
    if let Some(tail) = text.get(start..)
        && !tail.is_empty()
    {
        parts.push(tail.trim());
    }
    parts
}

/// Extract the terminal base identifier from a type or path expression, ignoring generic `<...>` arguments.
fn base_path_ident(expr: &str) -> Option<&str> {
    let trimmed = expr.trim().trim_start_matches('&');
    let without_generics = trimmed
        .split_once('<')
        .map_or(trimmed, |(head, _)| head)
        .trim();
    without_generics
        .rsplit("::")
        .next()
        .map(|seg| seg.trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '_'))
        .filter(|seg| !seg.is_empty())
}

/// Whether a Rust v0 mangled symbol denotes an inherent (`M`) or trait (`X`) impl item.
fn is_v0_impl_symbol(symbol: &str) -> bool {
    symbol.starts_with("_RNvM")
        || symbol.starts_with("_RNvX")
        || symbol.starts_with("_RINvM")
        || symbol.starts_with("_RINvX")
}

/// Detect whether `symbol` matches the qualified owner and function name of `identity`.
fn symbol_matches_identity(symbol: &str, identity: &str) -> bool {
    let parts = split_top_level_path(identity);
    let Some((&raw_fn, owner_parts)) = parts.split_last() else {
        return false;
    };
    let Some(local_name) = base_path_ident(raw_fn) else {
        return false;
    };
    let segments = symbol_identifier_segments(symbol);
    if segments.last().copied() != Some(local_name) {
        return false;
    }
    let prefix = segments
        .get(..segments.len().wrapping_sub(1))
        .unwrap_or(&[]);
    let Some(&parent) = owner_parts.last() else {
        return !is_v0_impl_symbol(symbol);
    };
    if let Some(inner) = parent
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        && let Some((self_ty, trait_ty)) = inner.split_once(" as ")
    {
        let self_ok = base_path_ident(self_ty).is_none_or(|ident| prefix.contains(&ident));
        let trait_ok = base_path_ident(trait_ty).is_none_or(|ident| prefix.contains(&ident));
        return self_ok && trait_ok;
    }
    let Some(owner_ident) = base_path_ident(parent) else {
        return !is_v0_impl_symbol(symbol);
    };
    let is_type_owner = owner_ident.chars().next().is_some_and(char::is_uppercase);
    if !is_type_owner && is_v0_impl_symbol(symbol) {
        return false;
    }
    prefix.contains(&owner_ident)
}

/// Fail closed when a selected function has zero mapped spans in `[start, end]` while LLVM
/// mapped a matching symbol in the same file to a single collapsed proc-macro line outside `[start, end]`.
fn check_proc_macro_span_collapse(
    item: &TargetItem<'_>,
    lines: LineSpan,
    metric: Option<Metrics>,
    collapsed: &[CollapsedSymbol],
) -> Result<(), CoverageError> {
    let Some(measured) = metric else {
        return Ok(());
    };
    if !measured.is_unobserved_empty() {
        return Ok(());
    }
    if let Some(entry) = collapsed.iter().find(|entry| {
        !entry.line.inside(lines)
            && symbol_matches_identity(&entry.symbol, item.identity.as_inner())
    }) {
        return Err(CoverageError::ProcMacroSpanCollapse {
            collapsed_line: entry.line.as_usize(),
            end_line: *lines.end(),
            file: item.file.clone(),
            identity: item.identity.as_inner().to_owned(),
            start_line: *lines.start(),
            symbol: entry.symbol.clone(),
        });
    }
    Ok(())
}

/// Cached per-span metrics for one public client's isolated unit, property, and combined runs.
struct ClientMetrics {
    /// Combined unit+property metrics indexed by file span slot (if any test ran).
    combined: Option<Vec<Metrics>>,
    /// Property suite metrics indexed by file span slot and executed test names.
    property: (Vec<TestName>, Option<Vec<Metrics>>),
    /// Collapsed single-line symbols observed in the property suite LLVM export.
    property_collapsed: Vec<CollapsedSymbol>,
    /// Unit suite metrics indexed by file span slot and executed test names.
    unit: (Vec<TestName>, Option<Vec<Metrics>>),
    /// Collapsed single-line symbols observed in the unit suite LLVM export.
    unit_collapsed: Vec<CollapsedSymbol>,
}

impl ClientMetrics {
    /// Whether both unit and property suites achieved complete coverage at `slot`.
    fn slot_covered(&self, slot: usize) -> bool {
        let unit_ok = self
            .unit
            .1
            .as_ref()
            .and_then(|rows| rows.get(slot))
            .is_some_and(|metrics| metrics.is_complete());
        let prop_ok = self
            .property
            .1
            .as_ref()
            .and_then(|rows| rows.get(slot))
            .is_some_and(|metrics| metrics.is_complete());
        unit_ok && prop_ok
    }
}

/// Cache key identifying one public client's test prefixes within one file and target.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ClientKey {
    /// Owning Cargo target identity `(package, kind, name)`.
    target: TargetKey,
    /// Canonical absolute source file path.
    file: PathBuf,
    /// Client unit, property, and external shorthand prefixes.
    prefixes: ClientPrefixes,
}

/// Return accepted external binary prefixes for one owner: always its canonical prefix, plus
/// its exact `<module>::<owner>::` shorthand when not disallowed by per-target collisions or an incomplete target inventory.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the driver when constructing mutation challenges"
)]
pub(crate) fn allowed_external_prefixes(
    canonical: &TestPrefix,
    shorthand: &ExternalShorthand,
    collisions: Option<&TargetExternalCollisions>,
    suite: SuiteClass,
) -> Result<Vec<TestPrefix>, CoverageError> {
    if let Some(entry) = collisions {
        if entry.ambiguous_canonicals.contains(canonical) {
            return Err(CoverageError::AmbiguousTestPrefix {
                canonical: canonical.as_inner().clone(),
            });
        }
        let canonical_str = canonical.as_inner().as_str();
        for module in entry.completeness.failed_modules() {
            let tail = if module.is_empty() {
                Some(canonical_str)
            } else {
                canonical_str.strip_prefix(&format!("{}::", module.join("::")))
            };
            let collides = tail
                .is_some_and(|rest| rest.starts_with("tests::") || rest.starts_with("proptests::"));
            if collides {
                return Err(CoverageError::UnverifiablePrefixUniqueness {
                    canonical: canonical.as_inner().clone(),
                });
            }
        }
    }
    let mut prefixes = vec![canonical.clone()];
    let blocked = collisions.is_some_and(|entry| {
        entry.completeness.is_incomplete()
            || match suite {
                SuiteClass::Unit => entry.unit.contains(shorthand),
                SuiteClass::Property => entry.property.contains(shorthand),
            }
    });
    if shorthand.as_test_prefix() != canonical && !blocked {
        prefixes.push(shorthand.as_test_prefix().clone());
    }
    Ok(prefixes)
}

/// Resolve which binary and test names own one suite (`tests` or `proptests`) for a client.
fn resolve_suite_binary<'bin>(
    production: &'bin InstrumentedBinary,
    external: Option<&'bin InstrumentedBinary>,
    canonical_prefix: &TestPrefix,
    external_shorthand: &ExternalShorthand,
    collisions: Option<&TargetExternalCollisions>,
    suite: SuiteClass,
) -> Result<(&'bin InstrumentedBinary, Vec<TestName>), CoverageError> {
    let prefixes =
        allowed_external_prefixes(canonical_prefix, external_shorthand, collisions, suite)?;
    let inline_tests = indexed_tests(production, slice::from_ref(canonical_prefix));
    if !inline_tests.is_empty() {
        return Ok((production, inline_tests));
    }
    if let Some(ext_binary) = external {
        let ext_tests = indexed_tests(ext_binary, &prefixes);
        if !ext_tests.is_empty() {
            return Ok((ext_binary, ext_tests));
        }
    }
    Ok((production, Vec::new()))
}

/// Measure unit, property, and combined metrics for one public client and release intermediate files.
#[expect(
    clippy::too_many_arguments,
    reason = "worker binds workspace paths, LLVM tools, binary metadata, span table, and client prefixes"
)]
fn measure_client(
    cov_work: &Path,
    tools: &LlvmTools,
    binary: &InstrumentedBinary,
    external_unit: Option<&InstrumentedBinary>,
    external_property: Option<&InstrumentedBinary>,
    collisions: Option<&TargetExternalCollisions>,
    id: usize,
    abs_file: &Path,
    spans: &[LineSpan],
    prefixes: &ClientPrefixes,
) -> Result<ClientMetrics, CoverageError> {
    let (unit_binary, unit_tests) = resolve_suite_binary(
        binary,
        external_unit,
        prefixes.unit(),
        prefixes.external_shorthand(),
        collisions,
        SuiteClass::Unit,
    )?;
    let (prop_binary, prop_tests) = resolve_suite_binary(
        binary,
        external_property,
        prefixes.property(),
        prefixes.external_shorthand(),
        collisions,
        SuiteClass::Property,
    )?;

    let mut unit_collapsed = Vec::new();
    let unit_raw = cov_work.join(format!("client-{id}.unit.profraw"));
    let unit_data = cov_work.join(format!("client-{id}.unit.profdata"));
    let unit_metrics = if unit_tests.is_empty() {
        None
    } else {
        run_suite_profile(unit_binary, &unit_tests, &unit_raw)?;
        let export = export_profile_json(
            tools,
            &[unit_raw.as_path()],
            &unit_data,
            &[unit_binary.path.as_path()],
            abs_file,
        )?;
        let _removed = fs::remove_file(&unit_data);
        unit_collapsed.extend(collect_collapsed_macro_symbols(&export, abs_file));
        Some(measure_spans(&export, abs_file, spans))
    };

    let mut property_collapsed = Vec::new();
    let prop_raw = cov_work.join(format!("client-{id}.property.profraw"));
    let prop_data = cov_work.join(format!("client-{id}.property.profdata"));
    let prop_metrics = if prop_tests.is_empty() {
        None
    } else {
        run_suite_profile(prop_binary, &prop_tests, &prop_raw)?;
        let export = export_profile_json(
            tools,
            &[prop_raw.as_path()],
            &prop_data,
            &[prop_binary.path.as_path()],
            abs_file,
        )?;
        let _removed = fs::remove_file(&prop_data);
        property_collapsed.extend(collect_collapsed_macro_symbols(&export, abs_file));
        Some(measure_spans(&export, abs_file, spans))
    };

    let mut combined_raws: Vec<&Path> = Vec::new();
    let mut combined_bins: Vec<&Path> = Vec::new();
    if unit_metrics.is_some() {
        combined_raws.push(unit_raw.as_path());
        combined_bins.push(unit_binary.path.as_path());
    }
    if prop_metrics.is_some() {
        combined_raws.push(prop_raw.as_path());
        if !combined_bins.contains(&prop_binary.path.as_path()) {
            combined_bins.push(prop_binary.path.as_path());
        }
    }
    let combined_metrics = if combined_raws.is_empty() {
        None
    } else {
        let combined_data = cov_work.join(format!("client-{id}.combined.profdata"));
        let export = export_profile_json(
            tools,
            &combined_raws,
            &combined_data,
            &combined_bins,
            abs_file,
        )?;
        let _removed = fs::remove_file(&combined_data);
        Some(measure_spans(&export, abs_file, spans))
    };

    let _removed_unit = fs::remove_file(&unit_raw);
    let _removed_prop = fs::remove_file(&prop_raw);

    Ok(ClientMetrics {
        combined: combined_metrics,
        property: (prop_tests, prop_metrics),
        property_collapsed,
        unit: (unit_tests, unit_metrics),
        unit_collapsed,
    })
}

/// Deduplicated span table per absolute source file and each item's slot index.
struct FileSpanIndex {
    /// Per-file list of unique [`LineSpan`] entries.
    by_file: BTreeMap<PathBuf, Vec<LineSpan>>,
    /// For each `TargetItem` index, its slot inside `by_file[&abs_file]`.
    item_slots: Vec<usize>,
}

/// Index unique line spans per absolute source file for every selected `TargetItem`.
fn index_file_spans(root: &Path, items: &[TargetItem<'_>]) -> FileSpanIndex {
    let mut by_file: BTreeMap<PathBuf, Vec<LineSpan>> = BTreeMap::new();
    let mut slot_lookup: BTreeMap<(PathBuf, LineSpan), usize> = BTreeMap::new();
    let mut item_slots = Vec::with_capacity(items.len());
    for item in items {
        let abs_file = root.join(item.file);
        let span = span_lines(item.source, item.span);
        let slot = match slot_lookup.entry((abs_file.clone(), span)) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let list = by_file.entry(abs_file).or_default();
                let next_slot = list.len();
                list.push(span);
                *entry.insert(next_slot)
            }
        };
        item_slots.push(slot);
    }
    FileSpanIndex {
        by_file,
        item_slots,
    }
}

/// Scheduled coverage work item for one unique public client.
struct ClientJob {
    /// Active external integration test targets for this client's package.
    external_targets: ExternalTestTargets,
    /// Cache key identifying this client.
    key: ClientKey,
    /// Span slot for public fail-fast checking.
    public_slot: Option<usize>,
}

/// Deduplicate all public-client coverage jobs across selected items.
fn collect_client_jobs(
    root: &Path,
    span_index: &FileSpanIndex,
    items: &[TargetItem<'_>],
    fail_fast: bool,
) -> Vec<ClientJob> {
    let public_limit = if fail_fast {
        items
            .iter()
            .position(|item| matches!(item.suites, OwnerSuites::Public(None)))
    } else {
        None
    };
    let active_items = public_limit.map_or(items, |stop| items.get(..stop).unwrap_or_default());
    let mut seen = BTreeSet::new();
    let mut jobs: Vec<ClientJob> = Vec::new();
    for (item, &slot) in active_items.iter().zip(span_index.item_slots.iter()) {
        if public_limit.is_some() && !item.suites.is_public() {
            continue;
        }
        let abs_file = root.join(item.file);
        let public_slot = item.suites.is_public().then_some(slot);
        for prefixes in item.suites.clients() {
            let key = ClientKey {
                target: TargetKey::new(
                    item.package.clone(),
                    item.target_kind,
                    item.target_name.clone(),
                ),
                file: abs_file.clone(),
                prefixes: prefixes.clone(),
            };
            if seen.insert(key.clone()) {
                jobs.push(ClientJob {
                    external_targets: item.external_targets,
                    key,
                    public_slot,
                });
            }
        }
    }
    jobs
}

/// Collect and execute all unique public-client coverage measurements in parallel.
#[expect(
    clippy::too_many_arguments,
    reason = "worker scheduler binds workspace paths, tools, binaries, spans, items, jobs, and fail-fast"
)]
fn populate_client_cache(
    root: &Path,
    cov_work: &Path,
    tools: &LlvmTools,
    binaries: &BTreeMap<BinaryKey<'_>, InstrumentedBinary>,
    shorthand_table: &ExternalShorthandTable,
    span_index: &FileSpanIndex,
    items: &[TargetItem<'_>],
    max_workers: Option<NonZeroUsize>,
    fail_fast: bool,
) -> Result<BTreeMap<ClientKey, ClientMetrics>, CoverageError> {
    let jobs = collect_client_jobs(root, span_index, items, fail_fast);
    let workers = max_workers
        .map_or_else(
            || thread::available_parallelism().map_or(1, NonZeroUsize::get),
            NonZeroUsize::get,
        )
        .min(jobs.len().max(1));
    let cursor = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let results: Result<Vec<Vec<(ClientKey, ClientMetrics)>>, CoverageError> =
        thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                handles.push(scope.spawn(
                    || -> Result<Vec<(ClientKey, ClientMetrics)>, CoverageError> {
                        let mut local = Vec::new();
                        loop {
                            if fail_fast && stopped.load(Ordering::Relaxed) {
                                break;
                            }
                            let index = cursor.fetch_add(1, Ordering::Relaxed);
                            let Some(job) = jobs.get(index) else {
                                break;
                            };
                            let key = &job.key;
                            let target_key = &key.target;
                            let package = target_key.package();
                            let bin_key = BinaryKey {
                                package,
                                spec: BinarySpec::Production(*target_key.kind(), target_key.name()),
                            };
                            let binary = binaries.get(&bin_key).ok_or(
                                CoverageError::MissingBuiltBinary {
                                    role: BinaryRole::CoverageClient,
                                },
                            )?;
                            let ext_bin = |opt: Option<ExternalTestTarget>| {
                                let ext = opt?;
                                binaries.get(&BinaryKey {
                                    package,
                                    spec: BinarySpec::ExternalTest(ext),
                                })
                            };
                            let external_unit = ext_bin(job.external_targets.unit());
                            let external_property = ext_bin(job.external_targets.property());
                            let target_collisions = shorthand_table.get(target_key);
                            let spans = span_index
                                .by_file
                                .get(&key.file)
                                .map_or(&[][..], Vec::as_slice);
                            let metrics = measure_client(
                                cov_work,
                                tools,
                                binary,
                                external_unit,
                                external_property,
                                target_collisions,
                                index,
                                &key.file,
                                spans,
                                &key.prefixes,
                            )?;
                            if fail_fast
                                && let Some(slot) = job.public_slot
                                && !metrics.slot_covered(slot)
                            {
                                stopped.store(true, Ordering::Relaxed);
                            }
                            local.push((key.clone(), metrics));
                        }
                        Ok(local)
                    },
                ));
            }
            let mut batches = Vec::with_capacity(workers);
            for handle in handles {
                let batch = handle
                    .join()
                    .map_err(|_panic| CoverageError::CoverageWorkerPanicked)??;
                batches.push(batch);
            }
            Ok(batches)
        });
    let mut cache = BTreeMap::new();
    for batch in results? {
        for (key, metrics) in batch {
            cache.insert(key, metrics);
        }
    }
    Ok(cache)
}

/// Build a typed suite coverage result from measured span metrics.
fn suite_coverage(tests: &[TestName], metrics: Option<Metrics>) -> SuiteCoverage {
    metrics.map_or(SuiteCoverage::NoMatchingTests, |measured| {
        SuiteCoverage::Measured {
            metrics: measured,
            tests_run: tests.to_vec(),
        }
    })
}

/// Measure standalone unit, property, and combined coverage for one public function.
fn measure_public_item(
    root: &Path,
    item: &TargetItem<'_>,
    prefixes: Option<&ClientPrefixes>,
    slot: usize,
    cache: &BTreeMap<ClientKey, ClientMetrics>,
) -> Result<CoverageRow, CoverageError> {
    let lines = span_lines(item.source, item.span);
    let Some(client_prefixes) = prefixes else {
        return Ok(CoverageRow {
            detail: CoverageDetail::Public {
                combined: CombinedCoverage::NoMatchingTests,
                property: SuiteCoverage::NoMatchingTests,
                unit: SuiteCoverage::NoMatchingTests,
            },
            file: item.file.clone(),
            function: item.identity.clone(),
            package: item.package.clone(),
            span_lines: lines,
            target: item.target_name.clone(),
        });
    };
    let abs_file = root.join(item.file);
    let key = ClientKey {
        target: TargetKey::new(
            item.package.clone(),
            item.target_kind,
            item.target_name.clone(),
        ),
        file: abs_file,
        prefixes: client_prefixes.clone(),
    };
    let client = cache
        .get(&key)
        .ok_or(CoverageError::MissingCachedClientMetrics { public: true })?;
    let unit_metric = client
        .unit
        .1
        .as_ref()
        .and_then(|rows| rows.get(slot).copied());
    let prop_metric = client
        .property
        .1
        .as_ref()
        .and_then(|rows| rows.get(slot).copied());
    let combined_metric = client
        .combined
        .as_ref()
        .and_then(|rows| rows.get(slot).copied());
    check_proc_macro_span_collapse(item, lines, unit_metric, &client.unit_collapsed)?;
    check_proc_macro_span_collapse(item, lines, prop_metric, &client.property_collapsed)?;
    Ok(CoverageRow {
        detail: CoverageDetail::Public {
            combined: combined_metric.map_or(
                CombinedCoverage::NoMatchingTests,
                CombinedCoverage::Measured,
            ),
            property: suite_coverage(&client.property.0, prop_metric),
            unit: suite_coverage(&client.unit.0, unit_metric),
        },
        file: item.file.clone(),
        function: item.identity.clone(),
        package: item.package.clone(),
        span_lines: lines,
        target: item.target_name.clone(),
    })
}

/// Measure coverage of a private helper strictly through each public client method in its module.
fn measure_private_item(
    root: &Path,
    item: &TargetItem<'_>,
    clients: &[ClientPrefixes],
    slot: usize,
    cache: &BTreeMap<ClientKey, ClientMetrics>,
) -> Result<CoverageRow, CoverageError> {
    let lines = span_lines(item.source, item.span);
    let abs_file = root.join(item.file);
    let mut measured_clients = PrivateClients::new();

    for prefixes in clients {
        let key = ClientKey {
            target: TargetKey::new(
                item.package.clone(),
                item.target_kind,
                item.target_name.clone(),
            ),
            file: abs_file.clone(),
            prefixes: prefixes.clone(),
        };
        let client = cache
            .get(&key)
            .ok_or(CoverageError::MissingCachedClientMetrics { public: false })?;
        let unit_metric = client
            .unit
            .1
            .as_ref()
            .and_then(|rows| rows.get(slot).copied());
        let prop_metric = client
            .property
            .1
            .as_ref()
            .and_then(|rows| rows.get(slot).copied());
        check_proc_macro_span_collapse(item, lines, unit_metric, &client.unit_collapsed)?;
        check_proc_macro_span_collapse(item, lines, prop_metric, &client.property_collapsed)?;
        let unit_ok = unit_metric.is_some_and(Metrics::is_complete);
        let prop_ok = prop_metric.is_some_and(Metrics::is_complete);
        let combined_ok = client
            .combined
            .as_ref()
            .and_then(|rows| rows.get(slot))
            .is_some_and(|measured| measured.is_complete());
        if unit_ok || prop_ok || combined_ok {
            let outcome = PrivateClientCoverage {
                combined_covered: combined_ok,
                property_covered: prop_ok,
                unit_covered: unit_ok,
            };
            if measured_clients.entries.get(prefixes) == Some(&outcome) {
                continue;
            }
            measured_clients.try_insert(prefixes.clone(), outcome)?;
        }
    }

    Ok(CoverageRow {
        detail: CoverageDetail::Private {
            clients: measured_clients,
        },
        file: item.file.clone(),
        function: item.identity.clone(),
        package: item.package.clone(),
        span_lines: lines,
        target: item.target_name.clone(),
    })
}

/// Run isolated unit and property coverage across every selected production owner.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling driver module"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "coverage execution binds checkout, target, metadata, items, shorthands, jobs, fail-fast, and journal"
)]
pub(crate) fn run(
    checkout: &Checkout,
    cargo_target: &Path,
    project: Option<&Value>,
    items: &[TargetItem<'_>],
    shorthand_table: &ExternalShorthandTable,
    jobs: Option<NonZeroUsize>,
    fail_fast: bool,
    journal: &Journal,
) -> Result<Summary, CoverageError> {
    let root = checkout.root();
    let tools = resolve_llvm_tools(root)?;
    let target_dirs = artifacts::cargo_target(root, cargo_target)?;
    let cov_target = target_dirs.effective().join("rti/coverage-target");
    fs::create_dir_all(&cov_target)?;
    let cov_work = tempfile::tempdir()?;

    let binaries = build_target_binaries(checkout, &cov_target, project, Some(&tools), items)?;

    let span_index = index_file_spans(root, items);
    let cache = populate_client_cache(
        root,
        cov_work.path(),
        &tools,
        &binaries,
        shorthand_table,
        &span_index,
        items,
        jobs,
        fail_fast,
    )?;
    let mut rows = Vec::with_capacity(items.len());
    let mut all_passed = true;

    for (item, &slot) in items.iter().zip(span_index.item_slots.iter()) {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow public ClientPrefixes directly from &OwnerSuites"
        )]
        let OwnerSuites::Public(prefixes) = item.suites else {
            continue;
        };
        if fail_fast && let Some(client_prefixes) = prefixes.as_ref() {
            let key = ClientKey {
                target: TargetKey::new(
                    item.package.clone(),
                    item.target_kind,
                    item.target_name.clone(),
                ),
                file: root.join(item.file),
                prefixes: client_prefixes.clone(),
            };
            if !cache.contains_key(&key) {
                continue;
            }
        }
        let row = measure_public_item(root, item, prefixes.as_ref(), slot, &cache)?;
        let passed = row.passed();
        all_passed &= passed;
        journal.record(&JournalEvent::activity(
            "coverage_measured",
            None,
            serde_json::to_value(&row)?,
        )?)?;
        rows.push(row);
        if fail_fast && !passed {
            return Ok(Summary { all_passed, rows });
        }
    }

    for (item, &slot) in items.iter().zip(span_index.item_slots.iter()) {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow private client prefixes directly from &OwnerSuites"
        )]
        if let OwnerSuites::Private(clients) = item.suites {
            let row = measure_private_item(root, item, clients, slot, &cache)?;
            let passed = row.passed();
            all_passed &= passed;
            journal.record(&JournalEvent::activity(
                "coverage_measured",
                None,
                serde_json::to_value(&row)?,
            )?)?;
            rows.push(row);
            if fail_fast && !passed {
                return Ok(Summary { all_passed, rows });
            }
        }
    }

    Ok(Summary { all_passed, rows })
}

/// Look up exact test names matching any prefix using the binary's pre-built prefix index.
fn indexed_tests(binary: &InstrumentedBinary, prefixes: &[TestPrefix]) -> Vec<TestName> {
    let mut found = Vec::new();
    for prefix in prefixes {
        if let Some(entries) = binary.by_prefix.get(prefix.without_trailing_colons()) {
            found.extend(entries.iter().cloned());
        }
    }
    found
}

/// Pair of a compiled test binary key and the exact test names to run in it.
type SuiteGroup<'item> = (BinaryKey<'item>, Vec<TestName>);

/// Resolve matching tests across both the production binary and any external `[[test]]` binary.
fn resolve_suite_entries<'item>(
    binaries: &BTreeMap<BinaryKey<'item>, InstrumentedBinary>,
    prod_key: BinaryKey<'item>,
    external_key: Option<BinaryKey<'item>>,
    canonical_prefix: &TestPrefix,
    external_shorthand: &ExternalShorthand,
    collisions: Option<&TargetExternalCollisions>,
    suite: SuiteClass,
) -> Result<Vec<SuiteGroup<'item>>, CoverageError> {
    let prefixes =
        allowed_external_prefixes(canonical_prefix, external_shorthand, collisions, suite)?;
    let mut resolved = Vec::new();
    let prod = binaries
        .get(&prod_key)
        .ok_or(CoverageError::MissingBuiltBinary {
            role: BinaryRole::ProductionTest,
        })?;
    let inline = indexed_tests(prod, slice::from_ref(canonical_prefix));
    if !inline.is_empty() {
        resolved.push((prod_key, inline));
    }
    if let Some(ext_key) = external_key {
        let ext = binaries
            .get(&ext_key)
            .ok_or(CoverageError::MissingBuiltBinary {
                role: BinaryRole::ExternalTest,
            })?;
        let found = indexed_tests(ext, &prefixes);
        if !found.is_empty() {
            resolved.push((ext_key, found));
        }
    }
    Ok(resolved)
}

/// Deduplicated exact test names per binary for an aggregate test-only pass.
struct AggregateTestPlan<'item> {
    /// Exact test names to run against each compiled binary.
    by_binary: BTreeMap<BinaryKey<'item>, BTreeSet<TestName>>,
    /// Missing-suite diagnostics for functions lacking unit or property tests.
    missing: Vec<String>,
    /// Exact property test identities mapped by `(binary, test_name)`.
    property_tests: BTreeSet<(BinaryKey<'item>, TestName)>,
    /// Exact unit test identities mapped by `(binary, test_name)`.
    unit_tests: BTreeSet<(BinaryKey<'item>, TestName)>,
}

/// Cache key identifying one resolved public owner's unit and property suite pair.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct OwnerResolutionKey<'item> {
    /// Production Cargo target binary key.
    prod_key: BinaryKey<'item>,
    /// Optional external unit integration test binary key.
    ext_unit: Option<BinaryKey<'item>>,
    /// Optional external property integration test binary key.
    ext_prop: Option<BinaryKey<'item>>,
    /// Client unit, property, and external shorthand prefixes.
    prefixes: &'item ClientPrefixes,
}

/// Merge any per-target shorthand and canonical-prefix collisions among selected public `items`.
fn item_external_collisions(
    items: &[TargetItem<'_>],
    base: &ExternalShorthandTable,
) -> ExternalShorthandTable {
    type TargetOwnerEntries<'item> =
        BTreeMap<TargetKey, Vec<(&'item FunctionIdentity, &'item ClientPrefixes)>>;

    let mut merged: ExternalShorthandTable = base.clone();
    let mut by_target: TargetOwnerEntries<'_> = BTreeMap::new();
    for item in items {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow public ClientPrefixes directly from &OwnerSuites"
        )]
        let OwnerSuites::Public(Some(prefixes)) = item.suites else {
            continue;
        };
        let target_key = TargetKey::new(
            item.package.clone(),
            item.target_kind,
            item.target_name.clone(),
        );
        by_target
            .entry(target_key)
            .or_default()
            .push((item.identity, prefixes));
    }
    for (target_key, owners) in by_target {
        let mut unit_shorthands: BTreeMap<&ExternalShorthand, BTreeSet<&FunctionIdentity>> =
            BTreeMap::new();
        let mut prop_shorthands: BTreeMap<&ExternalShorthand, BTreeSet<&FunctionIdentity>> =
            BTreeMap::new();
        let mut all_canonicals: BTreeMap<&TestPrefix, BTreeSet<&FunctionIdentity>> =
            BTreeMap::new();
        let mut unit_canonicals: BTreeSet<&TestPrefix> = BTreeSet::new();
        let mut prop_canonicals: BTreeSet<&TestPrefix> = BTreeSet::new();
        for (identity, prefixes) in owners {
            unit_canonicals.insert(prefixes.unit());
            prop_canonicals.insert(prefixes.property());
            all_canonicals
                .entry(prefixes.unit())
                .or_default()
                .insert(identity);
            all_canonicals
                .entry(prefixes.property())
                .or_default()
                .insert(identity);
            let shorthand = prefixes.external_shorthand();
            unit_shorthands
                .entry(shorthand)
                .or_default()
                .insert(identity);
            prop_shorthands
                .entry(shorthand)
                .or_default()
                .insert(identity);
        }
        let entry = merged.entry(target_key).or_default();
        for (canon, ids) in &all_canonicals {
            if ids.len() > 1 {
                entry.ambiguous_canonicals.insert((*canon).clone());
            }
        }
        for (shorthand, ids) in unit_shorthands {
            if ids.len() > 1 || unit_canonicals.contains(shorthand.as_test_prefix()) {
                entry.unit.insert(shorthand.clone());
            }
        }
        for (shorthand, ids) in prop_shorthands {
            if ids.len() > 1 || prop_canonicals.contains(shorthand.as_test_prefix()) {
                entry.property.insert(shorthand.clone());
            }
        }
    }
    merged
}

/// Record one suite's resolved test groups into the aggregate plan's per-binary and per-suite sets.
fn record_suite_groups<'item>(
    groups: Vec<SuiteGroup<'item>>,
    suite_set: &mut BTreeSet<(BinaryKey<'item>, TestName)>,
    by_binary: &mut BTreeMap<BinaryKey<'item>, BTreeSet<TestName>>,
) -> bool {
    let any = !groups.is_empty();
    for (bin_key, tests) in groups {
        for test in tests {
            suite_set.insert((bin_key, test.clone()));
            by_binary.entry(bin_key).or_default().insert(test);
        }
    }
    any
}

/// Count how many selected items share each qualified identity.
fn item_identity_counts<'item>(
    items: &[TargetItem<'item>],
) -> BTreeMap<&'item FunctionIdentity, usize> {
    let mut counts: BTreeMap<&'item FunctionIdentity, usize> = BTreeMap::new();
    for item in items {
        let count = counts.entry(item.identity).or_insert(0);
        *count = count.wrapping_add(1);
    }
    counts
}

/// Format a target item label, qualifying by file path when multiple selected items share an identity.
fn format_item_label(
    item: &TargetItem<'_>,
    identity_counts: &BTreeMap<&FunctionIdentity, usize>,
) -> String {
    if identity_counts.get(item.identity).copied().unwrap_or(0) > 1 {
        format!("{} in {}", item.identity, item.file)
    } else {
        item.identity.as_inner().clone()
    }
}

/// Resolve all selected functions' unit and property tests into one per-binary execution plan.
fn plan_aggregate_tests<'item>(
    binaries: &BTreeMap<BinaryKey<'item>, InstrumentedBinary>,
    items: &[TargetItem<'item>],
    shorthand_table: &ExternalShorthandTable,
) -> Result<AggregateTestPlan<'item>, CoverageError> {
    let effective_table = item_external_collisions(items, shorthand_table);
    let identity_counts = item_identity_counts(items);
    let mut plan = AggregateTestPlan {
        by_binary: BTreeMap::new(),
        missing: Vec::new(),
        property_tests: BTreeSet::new(),
        unit_tests: BTreeSet::new(),
    };
    let mut resolved_owners: BTreeMap<OwnerResolutionKey<'item>, (bool, bool)> = BTreeMap::new();
    for item in items {
        let is_public = item.suites.is_public();
        if is_public && item.suites.clients().is_empty() {
            plan.missing.push(format!(
                "missing unit and property test owners for {}",
                format_item_label(item, &identity_counts)
            ));
            continue;
        }
        let prod_key = BinaryKey {
            package: item.package,
            spec: BinarySpec::Production(item.target_kind, item.target_name),
        };
        let ext_unit = item.external_targets.unit().map(|target| BinaryKey {
            package: item.package,
            spec: BinarySpec::ExternalTest(target),
        });
        let ext_prop = item.external_targets.property().map(|target| BinaryKey {
            package: item.package,
            spec: BinarySpec::ExternalTest(target),
        });
        let target_key = TargetKey::new(
            item.package.clone(),
            item.target_kind,
            item.target_name.clone(),
        );
        let target_collisions = effective_table.get(&target_key);
        let mut any_complete_client = false;
        for prefixes in item.suites.clients() {
            let cache_key = OwnerResolutionKey {
                prod_key,
                ext_unit,
                ext_prop,
                prefixes,
            };
            let (has_unit, has_prop) = if let Some(&cached) = resolved_owners.get(&cache_key) {
                cached
            } else {
                let unit_groups = resolve_suite_entries(
                    binaries,
                    prod_key,
                    ext_unit,
                    prefixes.unit(),
                    prefixes.external_shorthand(),
                    target_collisions,
                    SuiteClass::Unit,
                )?;
                let prop_groups = resolve_suite_entries(
                    binaries,
                    prod_key,
                    ext_prop,
                    prefixes.property(),
                    prefixes.external_shorthand(),
                    target_collisions,
                    SuiteClass::Property,
                )?;
                let pair = (
                    record_suite_groups(unit_groups, &mut plan.unit_tests, &mut plan.by_binary),
                    record_suite_groups(prop_groups, &mut plan.property_tests, &mut plan.by_binary),
                );
                resolved_owners.insert(cache_key, pair);
                pair
            };
            if has_unit && has_prop {
                any_complete_client = true;
            } else if is_public {
                if !has_unit {
                    plan.missing.push(format!(
                        "missing unit tests for {}",
                        format_item_label(item, &identity_counts)
                    ));
                }
                if !has_prop {
                    plan.missing.push(format!(
                        "missing property tests for {}",
                        format_item_label(item, &identity_counts)
                    ));
                }
            } else {
                // Private helpers only need at least one public owner in the module with both suites.
            }
        }
        if !is_public && !any_complete_client {
            plan.missing.push(format!(
                "missing unit and property tests for public owners of {}",
                format_item_label(item, &identity_counts)
            ));
        }
    }
    Ok(plan)
}

/// Partition sorted test names into bounded argument batches well below OS `ARG_MAX`.
fn batch_test_names<'name>(
    tests: &'name BTreeSet<TestName>,
) -> Result<Vec<Vec<&'name TestName>>, CoverageError> {
    let mut batches: Vec<Vec<&'name TestName>> = Vec::new();
    let mut current: Vec<&'name TestName> = Vec::new();
    let mut current_bytes: usize = 0;
    for name in tests {
        let entry_bytes = name.as_inner().len().wrapping_add(1);
        if entry_bytes > MAX_ARG_BYTES {
            return Err(CoverageError::OversizedTestName {
                bytes: entry_bytes,
                max_bytes: MAX_ARG_BYTES,
                name: name.as_inner().clone(),
            });
        }
        if !current.is_empty() && current_bytes.wrapping_add(entry_bytes) > MAX_ARG_BYTES {
            batches.push(current);
            current = Vec::new();
            current_bytes = 0;
        }
        current.push(name);
        current_bytes = current_bytes.wrapping_add(entry_bytes);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    Ok(batches)
}

/// Compute the idle and hard wall-clock timeout budget for one supervised test batch.
fn batch_budget(test_count: usize) -> TimeoutBudget {
    let per_test = env::var("RTI_TEST_TIMEOUT_SECS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|&seconds| seconds > 0)
        .unwrap_or(DEFAULT_TEST_TIMEOUT_SECS);
    let count = u64::try_from(test_count).unwrap_or(u64::MAX);
    TimeoutBudget::from_scaled_secs(per_test, count, MAX_BATCH_TIMEOUT_SECS)
}

/// Verify that libtest executed every requested test with zero failures and zero ignored tests.
fn verify_libtest_output(stdout: &str, expected: &[&TestName]) -> bool {
    let summary_prefix = format!(
        "test result: ok. {} passed; 0 failed; 0 ignored; 0 measured;",
        expected.len()
    );
    result_body(stdout, &summary_prefix).is_some_and(|body| {
        expected
            .iter()
            .all(|name| has_result(body, name.as_inner(), LibtestStatus::Ok))
    })
}

/// Parse `(passed, failed)` counts from a libtest final `test result: ...` summary line.
fn parse_summary_counts(summary: &str) -> (usize, usize) {
    let passed = summary
        .split_once(" passed;")
        .and_then(|(before, _)| before.split_whitespace().last())
        .and_then(|num| num.parse::<usize>().ok())
        .unwrap_or(0);
    let failed = summary
        .split_once(" failed;")
        .and_then(|(before, _)| before.split_whitespace().last())
        .and_then(|num| num.parse::<usize>().ok())
        .unwrap_or(0);
    (passed, failed)
}

/// Identify which expected test names actually completed (`ok` or `FAILED`) in `stdout`.
fn completed_tests_in_output<'name>(
    stdout: &str,
    expected: &[&'name TestName],
) -> BTreeSet<&'name TestName> {
    let mut completed = BTreeSet::new();
    let expected_map: BTreeMap<&str, &'name TestName> = expected
        .iter()
        .copied()
        .map(|name| (name.as_inner().as_str(), name))
        .collect();
    if let Some((body, summary)) = stdout
        .trim_end()
        .rsplit_once('\n')
        .filter(|&(_, tail)| tail.starts_with("test result: "))
    {
        let (passed_count, failed_count) = parse_summary_counts(summary);
        let section_matches = |chunk: &&str, heading: &str, expected_len: usize| -> bool {
            let mut lines = chunk.trim_start_matches('\n').lines();
            if lines.next() != Some(heading) {
                return false;
            }
            let mut count: usize = 0;
            for line in lines {
                if !line.starts_with("    ") {
                    return false;
                }
                count = count.wrapping_add(1);
            }
            count == expected_len
        };
        if passed_count > 0
            && let Some(section) = body
                .split("\n\n")
                .find(|chunk| section_matches(chunk, "successes:", passed_count))
        {
            for line in section.trim_start_matches('\n').lines().skip(1) {
                if let Some(name) = line.strip_prefix("    ")
                    && let Some(&matched) = expected_map.get(name)
                {
                    completed.insert(matched);
                }
            }
        }
        if failed_count > 0
            && let Some(section) = body
                .rsplit("\n\n")
                .find(|chunk| section_matches(chunk, "failures:", failed_count))
        {
            for line in section.trim_start_matches('\n').lines().skip(1) {
                if let Some(name) = line.strip_prefix("    ")
                    && let Some(&matched) = expected_map.get(name)
                {
                    completed.insert(matched);
                }
            }
        }
        return completed;
    }
    for &name in expected {
        let raw = name.as_inner();
        let plain_prefix = format!("test {raw} ... ");
        let panic_prefix = format!("test {raw} - should panic ... ");
        if stdout.lines().any(|row| {
            (row.contains(&plain_prefix) || row.contains(&panic_prefix))
                && (row.ends_with("ok") || row.ends_with("FAILED"))
        }) {
            completed.insert(name);
        }
    }
    completed
}

/// Run the selected functions' unit and property tests in a fast aggregate pass without coverage or mutation.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling driver module"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "aggregate execution binds checkout, target, metadata, items, shorthands, jobs, fail-fast, and journal"
)]
#[expect(
    clippy::too_many_lines,
    reason = "aggregate test loop coordinates batch execution, completion accounting, and timeout reporting"
)]
pub(crate) fn run_tests(
    checkout: &Checkout,
    cargo_target: &Path,
    project: Option<&Value>,
    items: &[TargetItem<'_>],
    shorthand_table: &ExternalShorthandTable,
    jobs: Option<NonZeroUsize>,
    fail_fast: bool,
    journal: &Journal,
) -> Result<TestsReport, CoverageError> {
    let target_dirs = artifacts::cargo_target(checkout.root(), cargo_target)?;
    let effective_target = target_dirs.effective();
    fs::create_dir_all(effective_target)?;
    let binaries = build_target_binaries(checkout, effective_target, project, None, items)?;
    let plan = plan_aggregate_tests(&binaries, items, shorthand_table)?;
    let mut failures = Vec::new();
    let mut executed_unit: usize = 0;
    let mut executed_property: usize = 0;

    if !fail_fast || plan.missing.is_empty() {
        'binaries: for (&key, tests) in &plan.by_binary {
            let binary = binaries
                .get(&key)
                .ok_or(CoverageError::MissingBuiltBinary {
                    role: BinaryRole::CompiledTest,
                })?;
            let target_name = match key.spec {
                BinarySpec::ExternalTest(target) => target.cargo_test_name(),
                BinarySpec::Production(_, name) => name.as_inner().as_str(),
            };
            for batch in batch_test_names(tests)? {
                let mut command = Command::new(&binary.path);
                apply_test_runtime_env(
                    &mut command,
                    &binary.package_dir,
                    &binary.library_path,
                    &binary.cargo_env,
                );
                command.args(["--exact", "--format", "pretty", "--show-output"]);
                if let Some(threads) = jobs {
                    command.arg(format!("--test-threads={threads}"));
                }
                command.args(batch.iter().map(|name| name.as_inner().as_str()));
                let budget = batch_budget(batch.len());
                match checkout.run_with_timeout(&mut command, budget)? {
                    TimedOutput::TimedOut(output) => {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        let completed = completed_tests_in_output(&stdout, &batch);
                        for &test in &completed {
                            let test_key = (key, test.clone());
                            if plan.unit_tests.contains(&test_key) {
                                executed_unit = executed_unit.wrapping_add(1);
                            }
                            if plan.property_tests.contains(&test_key) {
                                executed_property = executed_property.wrapping_add(1);
                            }
                        }
                        let incomplete_names: Vec<TestName> = batch
                            .iter()
                            .copied()
                            .filter(|name| !completed.contains(name))
                            .cloned()
                            .collect();
                        let incomplete_list = incomplete_names
                            .iter()
                            .map(|name| name.as_inner().as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        let partial = diagnostic(&output);
                        let message = if partial.trim().is_empty() {
                            format!(
                                "test batch timed out after {}s idle / {}s total; incomplete tests: {incomplete_list}",
                                budget.idle().as_secs(),
                                budget.hard().as_secs(),
                            )
                        } else {
                            format!(
                                "test batch timed out after {}s idle / {}s total; incomplete tests: {incomplete_list}\n{partial}",
                                budget.idle().as_secs(),
                                budget.hard().as_secs(),
                            )
                        };
                        failures.push(TestBatchFailure {
                            incomplete_tests: Some(incomplete_names),
                            output: message,
                            package: key.package.clone(),
                            target: target_name.to_owned(),
                            tests: batch.len(),
                        });
                        if fail_fast {
                            break 'binaries;
                        }
                    }
                    TimedOutput::Exited(output) => {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        let completed = completed_tests_in_output(&stdout, &batch);
                        for &test in &completed {
                            let test_key = (key, test.clone());
                            if plan.unit_tests.contains(&test_key) {
                                executed_unit = executed_unit.wrapping_add(1);
                            }
                            if plan.property_tests.contains(&test_key) {
                                executed_property = executed_property.wrapping_add(1);
                            }
                        }
                        if !output.status.success() || !verify_libtest_output(&stdout, &batch) {
                            failures.push(TestBatchFailure {
                                incomplete_tests: None,
                                output: diagnostic(&output),
                                package: key.package.clone(),
                                target: target_name.to_owned(),
                                tests: batch.len(),
                            });
                            if fail_fast {
                                break 'binaries;
                            }
                        }
                    }
                }
            }
        }
    }

    let report = TestsReport {
        failures,
        missing: plan.missing,
        property_tests: executed_property,
        unit_tests: executed_unit,
    };
    journal.record(&JournalEvent::TestsExecuted {
        details: serde_json::to_value(&report)?,
    })?;
    Ok(report)
}

#[cfg(test)]
mod test_support {
    //! Fixtures and deterministic oracles for isolated coverage unit and property tests.
    #![expect(
        clippy::expect_used,
        reason = "test fixtures panic immediately on unexpected setup errors"
    )]
    #![expect(
        clippy::unwrap_used,
        reason = "test fixtures unwrap valid synthetic values"
    )]
    #![expect(
        clippy::indexing_slicing,
        reason = "test assertions verify exact output length before indexing"
    )]
    #![expect(
        clippy::disallowed_methods,
        reason = "synthetic fixture line counts saturate cleanly"
    )]

    use super::{TargetItem, run};
    use crate::checkout::{Checkout, git_command};
    use crate::workspace::{ExternalTestTarget, ExternalTestTargets, TargetKind};
    use crate::{FunctionSpan, Journal};
    use serde_json::{Value, json};
    use std::fs;
    use tempfile::TempDir;

    /// Subprocess probe executed via `--exact --ignored` by `package_cargo_env` tests.
    #[test]
    #[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
    fn assert_unset_cargo_defaults_to_cargo() {
        use crate::coverage::package_cargo_env;
        use std::env;
        use std::path::PathBuf;
        let pkg = env::var("RTI_TEST_PKG_NAME").expect("pkg name");
        let dir = PathBuf::from(format!("/repo/{pkg}"));
        let manifest = dir.join("Cargo.toml");
        let vars = package_cargo_env(None, &pkg, &manifest, &dir);
        assert_eq!(
            vars.first(),
            Some(&(String::from("CARGO"), String::from("cargo")))
        );
    }

    /// Build a synthetic LLVM JSON coverage payload exercising regions, branches, lines, and noise.
    pub(super) fn sample_export(
        file: &str,
        fn_count: u64,
        reg_count: u64,
        true_count: u64,
        false_count: u64,
        line_count: u64,
    ) -> Value {
        json!({
            "data": [{
                "functions": [
                    {
                        "filenames": [file, "/other.rs"],
                        "count": fn_count,
                        "regions": [
                            "not_an_array",
                            [1, 1],
                            [2, 1, 4, 2, reg_count, 0, 0, 0],
                            [2, 1, 4, 2, 0, 0, 0, 1],
                            [2, 1, 4, 2, 0, 1, 0, 0],
                            [20, 1, 22, 2, 5, 0, 0, 0]
                        ],
                        "branches": [
                            "not_an_array",
                            [2, 1],
                            [3, 5, 3, 12, true_count, false_count, 0, 0, 4],
                            [3, 5, 3, 12, 0, 0, 0, 0, 0],
                            [3, 5, 3, 12, 0, 0, 1, 0, 4]
                        ]
                    },
                    {
                        "filenames": ["/other.rs"],
                        "count": 9,
                        "regions": [[2, 1, 4, 2, 9, 0, 0, 0]]
                    }
                ],
                "files": [
                    {
                        "filename": "/other.rs",
                        "segments": [[2, 1, 9, true, true, false]]
                    },
                    {
                        "filename": file,
                        "segments": [
                            "not_an_array",
                            [2, 1],
                            [2, 1, 0, false, false, false],
                            [2, 1, 0, true, false, true],
                            [2, 1, line_count, true, true, false],
                            [2, 5, line_count.saturating_add(1), true, true, false],
                            [3, 1, line_count, true, true, false],
                            [25, 1, 9, true, true, false]
                        ]
                    }
                ]
            }]
        })
    }

    /// Build a minimal committed Cargo crate with a public function, a private helper,
    /// an untested public function, and optional failing/missing branches.
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end fixture sets up a real Git + Cargo crate and verifies three coverage items"
    )]
    pub(super) fn check_end_to_end(include_branch_value: i32) {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        fs::create_dir_all(root.join("src")).expect("src dir");
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"cov_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("Cargo.toml");
        fs::write(
            root.join("Cargo.lock"),
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"cov_fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("Cargo.lock");
        let source = format!(
            "fn helper(x: i32) -> i32 {{\n    if x > 0 {{ x }} else {{ 0 }}\n}}\n\n\
pub fn covered(x: i32) -> i32 {{\n    helper(x)\n}}\n\n\
pub fn uncovered(x: i32) -> i32 {{\n    x\n}}\n\n\
#[cfg(test)]\nmod tests {{\n    mod covered {{\n        #[test]\n        fn covers_both() {{\n            assert_eq!(crate::covered({include_branch_value}), {include_branch_value});\n            assert_eq!(crate::covered(0), 0);\n        }}\n    }}\n}}\n\n\
#[cfg(test)]\nmod proptests {{\n    mod covered {{\n        #[test]\n        fn prop_covers_both() {{\n            assert_eq!(std::env::var(\"PROPTEST_DISABLE_FAILURE_PERSISTENCE\").as_deref(), Ok(\"1\"));\n            assert!(std::env::var(\"PROPTEST_RNG_SEED\").is_ok());\n            assert_eq!(crate::covered({include_branch_value}), {include_branch_value});\n            assert_eq!(crate::covered(-1), 0);\n        }}\n    }}\n}}\n"
        );
        fs::write(root.join("src/lib.rs"), &source).expect("src/lib.rs");

        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "test@example.com"][..],
            &["config", "user.name", "Test"][..],
            &["add", "."][..],
            &["commit", "-q", "-m", "init"][..],
        ] {
            let status = git_command(root).args(args).status().expect("git init");
            assert!(status.success(), "git {args:?} failed");
        }

        let checkout = Checkout::capture(root, &root.join("target"), &[]).expect("checkout");
        let helper_start = source.find("fn helper").unwrap();
        let helper_end = source.find("\n\npub fn covered").unwrap();
        let covered_start = source.find("pub fn covered").unwrap();
        let covered_end = source.find("\n\npub fn uncovered").unwrap();
        let uncovered_start = source.find("pub fn uncovered").unwrap();
        let uncovered_end = source.find("\n\n#[cfg(test)]").unwrap();

        let covered_client =
            super::ClientPrefixes::from_contract::<&str, _>(&[], &["covered"]).expect("client");
        let uncovered_client =
            super::ClientPrefixes::from_contract::<&str, _>(&[], &["uncovered"]).expect("client");
        let covered_suites = super::OwnerSuites::Public(Some(covered_client.clone()));
        let uncovered_suites = super::OwnerSuites::Public(Some(uncovered_client));
        let helper_suites = super::OwnerSuites::Private(vec![covered_client]);

        let pkg = super::PackageName::try_new("cov_fixture".to_owned()).expect("pkg");
        let tgt = super::TargetName::try_new("cov_fixture".to_owned()).expect("tgt");
        let file = super::SourcePath::try_new("src/lib.rs".to_owned()).expect("file");
        let id_covered = super::FunctionIdentity::try_new("covered".to_owned()).expect("id");
        let id_uncovered = super::FunctionIdentity::try_new("uncovered".to_owned()).expect("id");
        let id_helper = super::FunctionIdentity::try_new("helper".to_owned()).expect("id");
        let items = vec![
            TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &file,
                identity: &id_covered,
                package: &pkg,
                source: &source,
                span: FunctionSpan::new(covered_start, covered_end).unwrap(),
                suites: &covered_suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            },
            TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &file,
                identity: &id_uncovered,
                package: &pkg,
                source: &source,
                span: FunctionSpan::new(uncovered_start, uncovered_end).unwrap(),
                suites: &uncovered_suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            },
            TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &file,
                identity: &id_helper,
                package: &pkg,
                source: &source,
                span: FunctionSpan::new(helper_start, helper_end).unwrap(),
                suites: &helper_suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            },
        ];

        let run_dir = root.join("target/rti/run-test");
        fs::create_dir_all(&run_dir).expect("run dir");
        let journal = Journal::create(&run_dir, checkout.tree()).expect("journal");
        let empty = super::ExternalShorthandTable::new();
        let summary = run(
            &checkout,
            &root.join("target"),
            None,
            &items,
            &empty,
            None,
            false,
            &journal,
        )
        .expect("coverage run");

        assert!(!summary.all_passed);
        assert_eq!(summary.rows.len(), 3);
        assert_eq!(summary.rows[0].function.as_inner(), "covered");
        assert!(summary.rows[0].passed());
        assert_eq!(summary.rows[1].function.as_inner(), "uncovered");
        assert!(!summary.rows[1].passed());
        assert_eq!(summary.rows[2].function.as_inner(), "helper");
        assert!(summary.rows[2].passed());
    }

    /// Verify that `coverage::run(..., fail_fast = true)` stops scheduling clients at the first
    /// `OwnerSuites::Public(None)` without executing a later poisoned client test.
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end fixture sets up a real Git + Cargo crate with a poisoned post-shim client"
    )]
    pub(super) fn check_fail_fast_stops_before_poisoned_client(include_branch_value: i32) {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        fs::create_dir_all(root.join("src")).expect("src dir");
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"cov_ff_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("Cargo.toml");
        fs::write(
            root.join("Cargo.lock"),
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"cov_ff_fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("Cargo.lock");
        let source = format!(
            "fn helper(x: i32) -> i32 {{\n    if x > 0 {{ x }} else {{ 0 }}\n}}\n\n\
pub fn covered(x: i32) -> i32 {{\n    helper(x)\n}}\n\n\
pub fn uncovered(x: i32) -> i32 {{\n    x\n}}\n\n\
pub fn poisoned(x: i32) -> i32 {{\n    x\n}}\n\n\
#[cfg(test)]\nmod tests {{\n    mod covered {{\n        #[test]\n        fn covers_both() {{\n            assert_eq!(crate::covered({include_branch_value}), {include_branch_value});\n            assert_eq!(crate::covered(0), 0);\n        }}\n    }}\n\n    mod poisoned {{\n        #[test]\n        fn must_not_run_under_fail_fast() {{\n            panic!(\"later client after Public(None) must not run under fail_fast\");\n        }}\n    }}\n}}\n\n\
#[cfg(test)]\nmod proptests {{\n    mod covered {{\n        #[test]\n        fn prop_covers_both() {{\n            assert_eq!(crate::covered({include_branch_value}), {include_branch_value});\n            assert_eq!(crate::covered(-1), 0);\n        }}\n    }}\n}}\n"
        );
        fs::write(root.join("src/lib.rs"), &source).expect("src/lib.rs");

        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "test@example.com"][..],
            &["config", "user.name", "Test"][..],
            &["add", "."][..],
            &["commit", "-q", "-m", "init"][..],
        ] {
            let status = git_command(root).args(args).status().expect("git init");
            assert!(status.success(), "git {args:?} failed");
        }

        let checkout = Checkout::capture(root, &root.join("target"), &[]).expect("checkout");
        let helper_start = source.find("fn helper").unwrap();
        let helper_end = source.find("\n\npub fn covered").unwrap();
        let covered_start = source.find("pub fn covered").unwrap();
        let covered_end = source.find("\n\npub fn uncovered").unwrap();
        let uncovered_start = source.find("pub fn uncovered").unwrap();
        let uncovered_end = source.find("\n\npub fn poisoned").unwrap();
        let poisoned_start = source.find("pub fn poisoned").unwrap();
        let poisoned_end = source.find("\n\n#[cfg(test)]").unwrap();

        let covered_client =
            super::ClientPrefixes::from_contract::<&str, _>(&[], &["covered"]).expect("client");
        let poisoned_client =
            super::ClientPrefixes::from_contract::<&str, _>(&[], &["poisoned"]).expect("client");
        let covered_suites = super::OwnerSuites::Public(Some(covered_client.clone()));
        let helper_suites = super::OwnerSuites::Private(vec![covered_client]);
        let shim_suites = super::OwnerSuites::Public(None);
        let poisoned_suites = super::OwnerSuites::Public(Some(poisoned_client));

        let pkg = super::PackageName::try_new("cov_ff_fixture".to_owned()).expect("pkg");
        let tgt = super::TargetName::try_new("cov_ff_fixture".to_owned()).expect("tgt");
        let file = super::SourcePath::try_new("src/lib.rs".to_owned()).expect("file");
        let id_covered = super::FunctionIdentity::try_new("covered".to_owned()).expect("id");
        let id_helper = super::FunctionIdentity::try_new("helper".to_owned()).expect("id");
        let id_uncovered = super::FunctionIdentity::try_new("uncovered".to_owned()).expect("id");
        let id_poisoned = super::FunctionIdentity::try_new("poisoned".to_owned()).expect("id");

        let fail_fast_items = vec![
            TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &file,
                identity: &id_covered,
                package: &pkg,
                source: &source,
                span: FunctionSpan::new(covered_start, covered_end).unwrap(),
                suites: &covered_suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            },
            TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &file,
                identity: &id_helper,
                package: &pkg,
                source: &source,
                span: FunctionSpan::new(helper_start, helper_end).unwrap(),
                suites: &helper_suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            },
            TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &file,
                identity: &id_uncovered,
                package: &pkg,
                source: &source,
                span: FunctionSpan::new(uncovered_start, uncovered_end).unwrap(),
                suites: &shim_suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            },
            TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &file,
                identity: &id_poisoned,
                package: &pkg,
                source: &source,
                span: FunctionSpan::new(poisoned_start, poisoned_end).unwrap(),
                suites: &poisoned_suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            },
        ];
        let ff_dir = root.join("target/rti/run-fail-fast");
        fs::create_dir_all(&ff_dir).expect("fail-fast run dir");
        let ff_journal = Journal::create(&ff_dir, checkout.tree()).expect("fail-fast journal");
        let empty = super::ExternalShorthandTable::new();
        let ff_summary = run(
            &checkout,
            &root.join("target"),
            None,
            &fail_fast_items,
            &empty,
            Some(super::NonZeroUsize::MIN),
            true,
            &ff_journal,
        )
        .expect("fail-fast coverage run must stop before poisoned client");
        assert!(!ff_summary.all_passed);
        assert_eq!(ff_summary.rows.len(), 2);
        assert_eq!(ff_summary.rows[0].function.as_inner(), "covered");
        assert!(ff_summary.rows[0].passed());
        assert_eq!(ff_summary.rows[1].function.as_inner(), "uncovered");
        assert!(!ff_summary.rows[1].passed());
    }

    /// Build a library crate with zero `#[cfg(test)]` in `src/` and standalone external
    /// `tests/unit.rs` + `tests/property.rs` binaries, verifying full 4-axis coverage.
    pub(super) fn check_external_blackbox_targets() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        fs::create_dir_all(root.join("src")).expect("src dir");
        fs::create_dir_all(root.join("tests/unit")).expect("tests/unit dir");
        fs::create_dir_all(root.join("tests/property")).expect("tests/property dir");
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"ext_cov\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("Cargo.toml");
        fs::write(
            root.join("Cargo.lock"),
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"ext_cov\"\nversion = \"0.1.0\"\n",
        )
        .expect("Cargo.lock");
        fs::write(root.join("src/lib.rs"), "pub mod ops;\n").expect("src/lib.rs");
        let ops_source = "pub fn clamp_pos(x: i32) -> i32 {\n    if x > 0 { x } else { 0 }\n}\n";
        fs::write(root.join("src/ops.rs"), ops_source).expect("src/ops.rs");
        fs::write(root.join("tests/unit/main.rs"), "mod ops;\n").expect("tests/unit/main.rs");
        fs::write(
            root.join("tests/unit/ops.rs"),
            "mod clamp_pos {\n    #[test]\n    fn covers_both() {\n        assert_eq!(ext_cov::ops::clamp_pos(3), 3);\n        assert_eq!(ext_cov::ops::clamp_pos(0), 0);\n    }\n}\n",
        )
        .expect("tests/unit/ops.rs");
        fs::write(root.join("tests/property/main.rs"), "mod ops;\n")
            .expect("tests/property/main.rs");
        fs::write(
            root.join("tests/property/ops.rs"),
            "mod clamp_pos {\n    #[test]\n    fn prop_covers_both() {\n        assert_eq!(ext_cov::ops::clamp_pos(5), 5);\n        assert_eq!(ext_cov::ops::clamp_pos(-2), 0);\n    }\n}\n",
        )
        .expect("tests/property/ops.rs");

        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "test@example.com"][..],
            &["config", "user.name", "Test"][..],
            &["add", "."][..],
            &["commit", "-q", "-m", "init"][..],
        ] {
            let status = git_command(root).args(args).status().expect("git init");
            assert!(status.success(), "git {args:?} failed");
        }

        let checkout = Checkout::capture(root, &root.join("target"), &[]).expect("checkout");
        let suites = super::OwnerSuites::Public(Some(
            super::ClientPrefixes::from_contract(&["ops"], &["clamp_pos"]).expect("client"),
        ));
        let mut external_targets = ExternalTestTargets::default();
        external_targets.insert(ExternalTestTarget::Unit);
        external_targets.insert(ExternalTestTarget::Property);
        let pkg = super::PackageName::try_new("ext_cov".to_owned()).expect("pkg");
        let tgt = super::TargetName::try_new("ext_cov".to_owned()).expect("tgt");
        let file = super::SourcePath::try_new("src/ops.rs".to_owned()).expect("file");
        let id = super::FunctionIdentity::try_new("ops::clamp_pos".to_owned()).expect("id");
        let items = vec![TargetItem {
            external_targets,
            file: &file,
            identity: &id,
            package: &pkg,
            source: ops_source,
            span: FunctionSpan::new(0, ops_source.len()).unwrap(),
            suites: &suites,
            target_kind: TargetKind::Lib,
            target_name: &tgt,
        }];

        let run_dir = root.join("target/rti/run-ext");
        fs::create_dir_all(&run_dir).expect("run dir");
        let journal = Journal::create(&run_dir, checkout.tree()).expect("journal");
        let empty = super::ExternalShorthandTable::new();
        let summary = run(
            &checkout,
            &root.join("target"),
            None,
            &items,
            &empty,
            None,
            false,
            &journal,
        )
        .expect("external coverage run");

        assert!(summary.all_passed, "{summary:?}");
        assert_eq!(summary.rows.len(), 1);
        assert!(summary.rows[0].passed());
        assert!(summary.rows[0].combined_passed());
        assert!(matches!(
            &summary.rows[0].detail,
            super::CoverageDetail::Public {
                combined: _combined,
                property,
                unit,
            } if unit.is_covered() && property.is_covered()
        ));
    }

    /// Verify `plan_aggregate_tests` qualifies colliding identities by file path while leaving unique identities unqualified.
    pub(super) fn check_aggregate_collision_labels(shared: &str, unique: &str) {
        use super::{
            BTreeMap, BinaryKey, BinarySpec, InstrumentedBinary, TargetItem, plan_aggregate_tests,
        };
        use crate::FunctionSpan;
        use crate::selection::{
            ClientPrefixes, ExternalShorthandTable, FunctionIdentity, OwnerSuites, TestName,
        };
        use crate::workspace::{ExternalTestTargets, PackageName, TargetKind, TargetName};
        use std::ffi::OsString;
        use std::path::PathBuf;

        let pkg = PackageName::try_new(String::from("demo")).expect("package");
        let target = TargetName::try_new(String::from("demo")).expect("target");
        let shared_id = FunctionIdentity::try_new(shared.to_owned()).expect("shared id");
        let unique_id = FunctionIdentity::try_new(unique.to_owned()).expect("unique id");
        let span = FunctionSpan::new(0, 1).expect("span");
        let empty: [&str; 0] = [];
        let shared_client =
            ClientPrefixes::from_contract(&empty, &[shared]).expect("shared prefixes");
        let unique_client =
            ClientPrefixes::from_contract(&empty, &[unique]).expect("unique prefixes");
        let lib_key = BinaryKey {
            package: &pkg,
            spec: BinarySpec::Production(TargetKind::Lib, &target),
        };
        let bin_key = BinaryKey {
            package: &pkg,
            spec: BinarySpec::Production(TargetKind::Bin, &target),
        };
        let lib_bin = InstrumentedBinary {
            by_prefix: BTreeMap::from([
                (
                    format!("tests::{shared}"),
                    vec![TestName::try_new(format!("tests::{shared}::ok")).expect("unit test")],
                ),
                (
                    format!("tests::{unique}"),
                    vec![TestName::try_new(format!("tests::{unique}::ok")).expect("unit test")],
                ),
            ]),
            cargo_env: Vec::new(),
            library_path: OsString::new(),
            package_dir: PathBuf::from("."),
            path: PathBuf::from("demo-lib"),
        };
        let bin_bin = InstrumentedBinary {
            by_prefix: BTreeMap::from([(
                format!("proptests::{shared}"),
                vec![TestName::try_new(format!("proptests::{shared}::ok")).expect("prop test")],
            )]),
            cargo_env: Vec::new(),
            library_path: OsString::new(),
            package_dir: PathBuf::from("."),
            path: PathBuf::from("demo-bin"),
        };
        let binaries = BTreeMap::from([(lib_key, lib_bin), (bin_key, bin_bin)]);
        let shared_suites = OwnerSuites::Public(Some(shared_client));
        let unique_suites = OwnerSuites::Public(Some(unique_client));
        let lib_file = super::SourcePath::try_new("src/lib.rs".to_owned()).expect("lib file");
        let main_file = super::SourcePath::try_new("src/main.rs".to_owned()).expect("main file");
        let other_file = super::SourcePath::try_new("src/other.rs".to_owned()).expect("other file");
        let make_item = |file, identity, suites, target_kind| TargetItem {
            external_targets: ExternalTestTargets::default(),
            file,
            identity,
            package: &pkg,
            source: "pub fn f() {}",
            span,
            suites,
            target_kind,
            target_name: &target,
        };
        let items = [
            make_item(&lib_file, &shared_id, &shared_suites, TargetKind::Lib),
            make_item(&main_file, &shared_id, &shared_suites, TargetKind::Bin),
            make_item(&other_file, &unique_id, &unique_suites, TargetKind::Lib),
        ];
        let plan = plan_aggregate_tests(&binaries, &items, &ExternalShorthandTable::new())
            .expect("aggregate plan");
        assert_eq!(
            plan.missing,
            vec![
                format!("missing property tests for {shared} in src/lib.rs"),
                format!("missing unit tests for {shared} in src/main.rs"),
                format!("missing property tests for {unique}"),
            ]
        );
    }

    /// Exercise aggregate test-only execution across passing, missing-suite, and failing fixtures.
    #[expect(
        clippy::too_many_lines,
        reason = "fixture builds one real Cargo crate and verifies passing, missing, and failing runs"
    )]
    pub(super) fn check_aggregate_tests(witness: i32) {
        use super::{TargetItem, run_tests};
        use crate::{FunctionSpan, Journal, checkout::Checkout, workspace::TargetKind};
        use std::process::Command as StdCommand;

        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        fs::create_dir_all(root.join("src")).expect("src dir");
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"agg_cov\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("manifest");
        fs::write(root.join(".gitignore"), "/target/\n").expect("gitignore");
        let lib_source = format!(
            "pub fn check(x: i32) -> bool {{ helper(x) }}\n\
             fn helper(x: i32) -> bool {{ x > 0 }}\n\
             pub fn missing_prop(x: i32) -> bool {{ x == 0 }}\n\
             pub fn broken(x: i32) -> bool {{ x > 0 }}\n\
             #[cfg(test)] mod tests {{\n\
                 mod check {{ #[test] fn ok() {{ assert!(super::super::check({witness})); }} }}\n\
                 mod missing_prop {{ #[test] fn ok() {{ assert!(super::super::missing_prop(0)); }} }}\n\
                 mod broken {{ #[test] fn fails() {{ assert!(!super::super::broken({witness})); }} }}\n\
             }}\n\
             #[cfg(test)] mod proptests {{\n\
                 mod check {{ #[test] fn ok() {{ assert!(super::super::check({witness})); }} }}\n\
                 mod broken {{ #[test] fn ok() {{ assert!(super::super::broken({witness})); }} }}\n\
             }}\n"
        );
        fs::write(root.join("src/lib.rs"), &lib_source).expect("lib.rs");
        let main_source = "pub fn missing_prop(x: i32) -> bool { x == 0 }\n\
             fn main() { let _unused = missing_prop(0); }\n\
             #[cfg(test)] mod proptests {\n\
                 mod missing_prop { #[test] fn ok() { assert!(super::super::missing_prop(0)); } }\n\
             }\n";
        fs::write(root.join("src/main.rs"), main_source).expect("main.rs");
        assert!(
            StdCommand::new("cargo")
                .current_dir(root)
                .args(["generate-lockfile", "--offline"])
                .status()
                .expect("cargo generate-lockfile")
                .success()
        );
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "RTI Test"],
            vec!["config", "user.email", "rti@example.com"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "init"],
        ] {
            assert!(
                StdCommand::new("git")
                    .current_dir(root)
                    .args(args)
                    .status()
                    .expect("git")
                    .success()
            );
        }

        let checkout = Checkout::capture(root, &root.join("target"), &[]).expect("checkout");
        let empty = super::ExternalShorthandTable::new();
        let span = FunctionSpan::new(0, lib_source.len()).unwrap();
        let pkg = super::PackageName::try_new("agg_cov".to_owned()).expect("pkg");
        let tgt = super::TargetName::try_new("agg_cov".to_owned()).expect("tgt");
        let file = super::SourcePath::try_new("src/lib.rs".to_owned()).expect("file");
        let make = |identity, suites| TargetItem {
            external_targets: ExternalTestTargets::default(),
            file: &file,
            identity,
            package: &pkg,
            source: &lib_source,
            span,
            suites,
            target_kind: TargetKind::Lib,
            target_name: &tgt,
        };

        let run_case = |label: &str, items: &[TargetItem<'_>], fail_fast| {
            let run_dir = root.join("target/rti").join(label);
            fs::create_dir_all(&run_dir).expect("run dir");
            let tree = checkout.tree();
            let journal = Journal::create(&run_dir, tree).expect("journal");
            let summary = run_tests(
                &checkout,
                &root.join("target"),
                None,
                items,
                &empty,
                None,
                fail_fast,
                &journal,
            )
            .expect("aggregate test pass");
            let terminal = json!({
                "working_tree": tree,
                "selection": label,
                "status": if summary.passed() { "passed" } else { "failed" },
                "mutants": [],
                "foundation_checks": [],
                "tests": summary,
            });
            journal.finish(&terminal).expect("finish journal");
            assert_eq!(
                Journal::replay(&run_dir).expect("replay journal"),
                Some(terminal)
            );
            summary
        };

        let id_check = super::FunctionIdentity::try_new("check".to_owned()).expect("id");
        let id_helper = super::FunctionIdentity::try_new("helper".to_owned()).expect("id");
        let id_missing = super::FunctionIdentity::try_new("missing_prop".to_owned()).expect("id");
        let id_broken = super::FunctionIdentity::try_new("broken".to_owned()).expect("id");

        let check_client =
            super::ClientPrefixes::from_contract::<&str, _>(&[], &["check"]).expect("client");
        let check_public = super::OwnerSuites::Public(Some(check_client.clone()));
        let check_private = super::OwnerSuites::Private(vec![check_client]);
        let passing = run_case(
            "run-agg-pass",
            &[
                make(&id_check, &check_public),
                make(&id_helper, &check_private),
            ],
            false,
        );
        assert!(passing.passed(), "{passing:?}");
        assert_eq!(passing.unit_tests, 1);
        assert_eq!(passing.property_tests, 1);

        let missing_suites = super::OwnerSuites::Public(Some(
            super::ClientPrefixes::from_contract::<&str, _>(&[], &["missing_prop"])
                .expect("client"),
        ));
        let missing = run_case(
            "run-agg-missing",
            &[make(&id_missing, &missing_suites)],
            false,
        );
        assert!(!missing.passed(), "{missing:?}");
        assert_eq!(missing.missing, ["missing property tests for missing_prop"]);

        let main_span = FunctionSpan::new(0, main_source.len()).expect("main span");
        let main_file = super::SourcePath::try_new("src/main.rs".to_owned()).expect("main file");
        let main_missing = TargetItem {
            external_targets: ExternalTestTargets::default(),
            file: &main_file,
            identity: &id_missing,
            package: &pkg,
            source: main_source,
            span: main_span,
            suites: &missing_suites,
            target_kind: TargetKind::Bin,
            target_name: &tgt,
        };
        let colliding = run_case(
            "run-agg-colliding",
            &[make(&id_missing, &missing_suites), main_missing],
            false,
        );
        assert!(!colliding.passed(), "{colliding:?}");
        assert_eq!(
            colliding.missing,
            [
                "missing property tests for missing_prop in src/lib.rs",
                "missing unit tests for missing_prop in src/main.rs",
            ]
        );

        let broken_suites = super::OwnerSuites::Public(Some(
            super::ClientPrefixes::from_contract::<&str, _>(&[], &["broken"]).expect("client"),
        ));
        let broken = run_case("run-agg-broken", &[make(&id_broken, &broken_suites)], true);
        assert!(!broken.passed(), "{broken:?}");
        assert_eq!(broken.failures.len(), 1);
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for isolated coverage calculation and execution.

    mod combined_coverage {
        #![expect(
            clippy::expect_used,
            reason = "fixed test axis counts satisfy missed <= total and JSON serialization is infallible"
        )]
        use super::super::{AxisCoverage, CombinedCoverage, FunctionHit, Metrics};
        use serde_json::json;

        mod is_covered {
            use super::{AxisCoverage, CombinedCoverage, FunctionHit, Metrics};

            #[test]
            fn true_only_when_measured_and_complete() {
                let complete = Metrics {
                    branches: AxisCoverage::try_new(0, 2).expect("0 <= 2"),
                    function: FunctionHit::Hit,
                    lines: AxisCoverage::try_new(0, 3).expect("0 <= 3"),
                    regions: AxisCoverage::try_new(0, 4).expect("0 <= 4"),
                };
                let incomplete = Metrics {
                    lines: AxisCoverage::try_new(1, 3).expect("1 <= 3"),
                    ..complete
                };
                assert!(CombinedCoverage::Measured(complete).is_covered());
                assert!(!CombinedCoverage::Measured(incomplete).is_covered());
                assert!(!CombinedCoverage::NoMatchingTests.is_covered());
            }
        }

        mod serialize {
            use super::{AxisCoverage, CombinedCoverage, FunctionHit, Metrics, json};

            #[test]
            fn serializes_measured_and_missing_variants_with_exact_wire_keys() {
                let complete = Metrics {
                    branches: AxisCoverage::try_new(0, 2).expect("0 <= 2"),
                    function: FunctionHit::Hit,
                    lines: AxisCoverage::try_new(0, 3).expect("0 <= 3"),
                    regions: AxisCoverage::try_new(0, 4).expect("0 <= 4"),
                };
                assert_eq!(
                    serde_json::to_value(CombinedCoverage::Measured(complete))
                        .expect("serialize measured"),
                    json!({
                        "covered": true,
                        "metrics": complete,
                    })
                );
                let incomplete = Metrics {
                    branches: AxisCoverage::try_new(1, 2).expect("1 <= 2"),
                    ..complete
                };
                assert_eq!(
                    serde_json::to_value(CombinedCoverage::Measured(incomplete))
                        .expect("serialize incomplete"),
                    json!({
                        "covered": false,
                        "metrics": incomplete,
                    })
                );
                assert_eq!(
                    serde_json::to_value(CombinedCoverage::NoMatchingTests)
                        .expect("serialize no matching tests"),
                    json!({
                        "covered": false,
                        "reason": "no matching unit or property tests found",
                    })
                );
            }
        }
    }

    mod suite_coverage {
        #![expect(
            clippy::expect_used,
            reason = "fixed test axis counts and test names are valid and JSON serialization is infallible"
        )]
        use super::super::{AxisCoverage, FunctionHit, Metrics, SuiteCoverage};
        use crate::selection::TestName;
        use serde_json::json;

        mod is_covered {
            use super::{AxisCoverage, FunctionHit, Metrics, SuiteCoverage, TestName};

            #[test]
            fn true_only_when_measured_and_complete() {
                let complete = Metrics {
                    branches: AxisCoverage::try_new(0, 2).expect("0 <= 2"),
                    function: FunctionHit::Hit,
                    lines: AxisCoverage::try_new(0, 3).expect("0 <= 3"),
                    regions: AxisCoverage::try_new(0, 4).expect("0 <= 4"),
                };
                let incomplete = Metrics {
                    regions: AxisCoverage::try_new(1, 4).expect("1 <= 4"),
                    ..complete
                };
                let test = TestName::try_new("tests::demo::case".to_owned()).expect("valid test");
                assert!(
                    SuiteCoverage::Measured {
                        metrics: complete,
                        tests_run: vec![test.clone()],
                    }
                    .is_covered()
                );
                assert!(
                    !SuiteCoverage::Measured {
                        metrics: incomplete,
                        tests_run: vec![test],
                    }
                    .is_covered()
                );
                assert!(!SuiteCoverage::NoMatchingTests.is_covered());
            }
        }

        mod serialize {
            use super::{AxisCoverage, FunctionHit, Metrics, SuiteCoverage, TestName, json};

            #[test]
            fn serializes_measured_and_missing_variants_with_exact_wire_keys() {
                let complete = Metrics {
                    branches: AxisCoverage::try_new(0, 2).expect("0 <= 2"),
                    function: FunctionHit::Hit,
                    lines: AxisCoverage::try_new(0, 3).expect("0 <= 3"),
                    regions: AxisCoverage::try_new(0, 4).expect("0 <= 4"),
                };
                let test = TestName::try_new("tests::demo::case".to_owned()).expect("valid test");
                assert_eq!(
                    serde_json::to_value(SuiteCoverage::Measured {
                        metrics: complete,
                        tests_run: vec![test.clone()],
                    })
                    .expect("serialize measured"),
                    json!({
                        "covered": true,
                        "tests_run": ["tests::demo::case"],
                        "metrics": complete,
                    })
                );
                let incomplete = Metrics {
                    lines: AxisCoverage::try_new(1, 3).expect("1 <= 3"),
                    ..complete
                };
                assert_eq!(
                    serde_json::to_value(SuiteCoverage::Measured {
                        metrics: incomplete,
                        tests_run: vec![test],
                    })
                    .expect("serialize incomplete"),
                    json!({
                        "covered": false,
                        "tests_run": ["tests::demo::case"],
                        "metrics": incomplete,
                    })
                );
                assert_eq!(
                    serde_json::to_value(SuiteCoverage::NoMatchingTests)
                        .expect("serialize missing"),
                    json!({
                        "covered": false,
                        "tests_run": [],
                        "reason": "no matching tests found",
                    })
                );
            }
        }
    }

    mod coverage_row {
        #![expect(
            clippy::expect_used,
            reason = "fixed test identities and line spans are valid and JSON serialization is infallible"
        )]
        use super::super::{
            AxisCoverage, CombinedCoverage, CoverageDetail, CoverageRow, FunctionHit, LineSpan,
            Metrics, SuiteCoverage,
        };
        use crate::selection::{FunctionIdentity, TestName};
        use crate::workspace::{PackageName, SourcePath, TargetName};
        use serde_json::json;

        fn sample_row(detail: CoverageDetail) -> CoverageRow {
            CoverageRow {
                detail,
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                function: FunctionIdentity::try_new("pkg::demo".to_owned()).expect("valid fn"),
                package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                span_lines: LineSpan::try_new(10, 20).expect("1 <= 10 <= 20"),
                target: TargetName::try_new("pkg".to_owned()).expect("valid target"),
            }
        }

        fn complete_metrics() -> Metrics {
            Metrics {
                branches: AxisCoverage::try_new(0, 2).expect("0 <= 2"),
                function: FunctionHit::Hit,
                lines: AxisCoverage::try_new(0, 3).expect("0 <= 3"),
                regions: AxisCoverage::try_new(0, 4).expect("0 <= 4"),
            }
        }

        mod passed {
            use super::super::super::{PrivateClientCoverage, PrivateClients};
            use super::{
                CombinedCoverage, CoverageDetail, SuiteCoverage, TestName, complete_metrics,
                sample_row,
            };
            use crate::selection::ClientPrefixes;

            #[test]
            fn checks_both_public_suites_or_nonempty_private_covering_clients() {
                let covered = SuiteCoverage::Measured {
                    metrics: complete_metrics(),
                    tests_run: vec![
                        TestName::try_new("tests::demo::case".to_owned()).expect("valid test"),
                    ],
                };
                let missing = SuiteCoverage::NoMatchingTests;

                assert!(
                    sample_row(CoverageDetail::Public {
                        combined: CombinedCoverage::Measured(complete_metrics()),
                        property: covered.clone(),
                        unit: covered.clone(),
                    })
                    .passed()
                );
                assert!(
                    !sample_row(CoverageDetail::Public {
                        combined: CombinedCoverage::Measured(complete_metrics()),
                        property: missing.clone(),
                        unit: covered.clone(),
                    })
                    .passed()
                );
                assert!(
                    !sample_row(CoverageDetail::Public {
                        combined: CombinedCoverage::Measured(complete_metrics()),
                        property: covered,
                        unit: missing,
                    })
                    .passed()
                );
                let pub_client =
                    ClientPrefixes::from_contract::<&str, _>(&[], &["pub_fn"]).expect("prefix");
                let other_client =
                    ClientPrefixes::from_contract::<&str, _>(&[], &["other_fn"]).expect("prefix");
                let mut passing_clients = PrivateClients::new();
                passing_clients
                    .try_insert(
                        pub_client.clone(),
                        PrivateClientCoverage {
                            combined_covered: true,
                            property_covered: true,
                            unit_covered: true,
                        },
                    )
                    .expect("unique");
                assert!(
                    sample_row(CoverageDetail::Private {
                        clients: passing_clients,
                    })
                    .passed()
                );
                let mut split_clients = PrivateClients::new();
                split_clients
                    .try_insert(
                        pub_client,
                        PrivateClientCoverage {
                            combined_covered: true,
                            property_covered: false,
                            unit_covered: true,
                        },
                    )
                    .expect("unique");
                split_clients
                    .try_insert(
                        other_client,
                        PrivateClientCoverage {
                            combined_covered: true,
                            property_covered: true,
                            unit_covered: false,
                        },
                    )
                    .expect("unique");
                assert!(
                    !sample_row(CoverageDetail::Private {
                        clients: split_clients,
                    })
                    .passed()
                );
            }
        }

        mod combined_passed {
            use super::super::super::{PrivateClientCoverage, PrivateClients};
            use super::{
                CombinedCoverage, CoverageDetail, SuiteCoverage, complete_metrics, sample_row,
            };
            use crate::selection::ClientPrefixes;

            #[test]
            fn checks_combined_metrics_for_public_or_combined_clients_for_private() {
                let pub_client =
                    ClientPrefixes::from_contract::<&str, _>(&[], &["pub_fn"]).expect("prefix");
                assert!(
                    sample_row(CoverageDetail::Public {
                        combined: CombinedCoverage::Measured(complete_metrics()),
                        property: SuiteCoverage::NoMatchingTests,
                        unit: SuiteCoverage::NoMatchingTests,
                    })
                    .combined_passed()
                );
                assert!(
                    !sample_row(CoverageDetail::Public {
                        combined: CombinedCoverage::NoMatchingTests,
                        property: SuiteCoverage::NoMatchingTests,
                        unit: SuiteCoverage::NoMatchingTests,
                    })
                    .combined_passed()
                );
                let mut combined_ok = PrivateClients::new();
                combined_ok
                    .try_insert(
                        pub_client.clone(),
                        PrivateClientCoverage {
                            combined_covered: true,
                            property_covered: false,
                            unit_covered: false,
                        },
                    )
                    .expect("unique");
                assert!(
                    sample_row(CoverageDetail::Private {
                        clients: combined_ok,
                    })
                    .combined_passed()
                );
                let mut combined_miss = PrivateClients::new();
                combined_miss
                    .try_insert(
                        pub_client,
                        PrivateClientCoverage {
                            combined_covered: false,
                            property_covered: false,
                            unit_covered: true,
                        },
                    )
                    .expect("unique");
                assert!(
                    !sample_row(CoverageDetail::Private {
                        clients: combined_miss,
                    })
                    .combined_passed()
                );
            }
        }

        mod serialize {
            use super::super::super::{PrivateClientCoverage, PrivateClients};
            use super::{
                CombinedCoverage, CoverageDetail, SuiteCoverage, TestName, complete_metrics, json,
                sample_row,
            };
            use crate::selection::ClientPrefixes;

            #[test]
            fn emits_exact_wire_schema_for_public_and_private_rows() {
                let metrics = complete_metrics();
                let unit = SuiteCoverage::Measured {
                    metrics,
                    tests_run: vec![
                        TestName::try_new("tests::demo::u".to_owned()).expect("valid test"),
                    ],
                };
                let property = SuiteCoverage::NoMatchingTests;
                let combined = CombinedCoverage::Measured(metrics);
                let public_row = sample_row(CoverageDetail::Public {
                    combined,
                    property: property.clone(),
                    unit: unit.clone(),
                });
                let start: usize = 10;
                let end: usize = 20;
                assert_eq!(
                    serde_json::to_value(&public_row).expect("serialize public row"),
                    json!({
                        "file": "src/lib.rs",
                        "function": "pkg::demo",
                        "visibility": "public",
                        "package": "pkg",
                        "target": "pkg",
                        "span_lines": [start, end],
                        "passed": false,
                        "combined_passed": true,
                        "unit": unit,
                        "property": property,
                        "combined": combined,
                    })
                );

                let pub_client =
                    ClientPrefixes::from_contract::<&str, _>(&[], &["pub_fn"]).expect("prefix");
                let other_client =
                    ClientPrefixes::from_contract::<&str, _>(&[], &["other_fn"]).expect("prefix");
                let mut clients = PrivateClients::new();
                clients
                    .try_insert(
                        pub_client,
                        PrivateClientCoverage {
                            combined_covered: true,
                            property_covered: true,
                            unit_covered: true,
                        },
                    )
                    .expect("unique");
                clients
                    .try_insert(
                        other_client,
                        PrivateClientCoverage {
                            combined_covered: false,
                            property_covered: false,
                            unit_covered: false,
                        },
                    )
                    .expect("unique");
                let private_row = sample_row(CoverageDetail::Private { clients });
                assert_eq!(
                    serde_json::to_value(&private_row).expect("serialize private row"),
                    json!({
                        "file": "src/lib.rs",
                        "function": "pkg::demo",
                        "visibility": "private",
                        "package": "pkg",
                        "target": "pkg",
                        "span_lines": [start, end],
                        "passed": true,
                        "combined_passed": true,
                        "covering_clients": ["tests::pub_fn::"],
                        "unit_clients": ["tests::pub_fn::"],
                        "property_clients": ["proptests::pub_fn::"],
                        "combined_clients": ["tests::pub_fn::"],
                    })
                );
            }

            #[test]
            fn sorts_serialized_private_client_arrays_lexicographically_by_prefix() {
                let start: usize = 10;
                let end: usize = 20;
                let root_alpha =
                    ClientPrefixes::from_contract::<&str, _>(&[], &["alpha"]).expect("alpha");
                let nested_alpha =
                    ClientPrefixes::from_contract(&["alpha"], &["beta"]).expect("nested");
                let mut ordered_clients = PrivateClients::new();
                ordered_clients
                    .try_insert(
                        root_alpha,
                        PrivateClientCoverage {
                            combined_covered: true,
                            property_covered: true,
                            unit_covered: true,
                        },
                    )
                    .expect("unique root");
                ordered_clients
                    .try_insert(
                        nested_alpha,
                        PrivateClientCoverage {
                            combined_covered: true,
                            property_covered: true,
                            unit_covered: true,
                        },
                    )
                    .expect("unique nested");
                let ordered_row = sample_row(CoverageDetail::Private {
                    clients: ordered_clients,
                });
                // Nested `alpha::tests::beta::` sorts before root `tests::alpha::` by serialized prefix string.
                assert_eq!(
                    serde_json::to_value(&ordered_row).expect("serialize ordered private row"),
                    json!({
                        "file": "src/lib.rs",
                        "function": "pkg::demo",
                        "visibility": "private",
                        "package": "pkg",
                        "target": "pkg",
                        "span_lines": [start, end],
                        "passed": true,
                        "combined_passed": true,
                        "covering_clients": ["alpha::tests::beta::", "tests::alpha::"],
                        "unit_clients": ["alpha::tests::beta::", "tests::alpha::"],
                        "property_clients": ["alpha::proptests::beta::", "proptests::alpha::"],
                        "combined_clients": ["alpha::tests::beta::", "tests::alpha::"],
                    })
                );
            }
        }
    }

    mod private_clients {
        #![expect(clippy::expect_used, reason = "fixed test prefixes are valid")]

        mod new {
            use super::super::super::PrivateClients;

            #[test]
            fn initializes_empty_collection_with_zero_covering_clients() {
                let empty = PrivateClients::new();
                assert_eq!(empty.covering_count(), 0);
            }
        }

        mod try_insert {
            use super::super::super::{PrivateClientCoverage, PrivateClients, PrivateClientsError};
            use crate::selection::ClientPrefixes;

            #[test]
            fn rejects_colliding_unit_or_property_prefixes_across_distinct_client_paths() {
                let full = PrivateClientCoverage {
                    combined_covered: true,
                    property_covered: true,
                    unit_covered: true,
                };
                let root_tests_f =
                    ClientPrefixes::from_contract::<&str, _>(&[], &["tests", "f"]).expect("root");
                let mod_tests_f =
                    ClientPrefixes::from_contract(&["tests"], &["f"]).expect("mod tests");
                assert_eq!(root_tests_f.unit(), mod_tests_f.unit());
                assert_ne!(root_tests_f.property(), mod_tests_f.property());

                let mut unit_set = PrivateClients::new();
                unit_set.try_insert(root_tests_f, full).expect("first ok");
                assert_eq!(
                    unit_set.try_insert(mod_tests_f.clone(), full),
                    Err(PrivateClientsError::DuplicateUnitPrefix {
                        prefix: mod_tests_f.unit().clone(),
                    })
                );

                let root_props_f =
                    ClientPrefixes::from_contract::<&str, _>(&[], &["proptests", "f"])
                        .expect("root prop");
                let mod_props_f =
                    ClientPrefixes::from_contract(&["proptests"], &["f"]).expect("mod prop");
                assert_ne!(root_props_f.unit(), mod_props_f.unit());
                assert_eq!(root_props_f.property(), mod_props_f.property());

                let mut prop_set = PrivateClients::new();
                prop_set.try_insert(root_props_f, full).expect("first ok");
                assert_eq!(
                    prop_set.try_insert(mod_props_f.clone(), full),
                    Err(PrivateClientsError::DuplicatePropertyPrefix {
                        prefix: mod_props_f.property().clone(),
                    })
                );
            }
        }

        mod covering_count {
            use super::super::super::{PrivateClientCoverage, PrivateClients};
            use crate::selection::ClientPrefixes;

            #[test]
            fn counts_only_clients_covering_both_standalone_suites() {
                let mut set = PrivateClients::new();
                assert_eq!(set.covering_count(), 0);
                for (name, unit_covered, property_covered, combined_covered) in [
                    ("unit_only", true, false, false),
                    ("prop_only", false, true, false),
                    ("comb_only", false, false, true),
                ] {
                    set.try_insert(
                        ClientPrefixes::from_contract::<&str, _>(&[], &[name]).expect("pfx"),
                        PrivateClientCoverage {
                            combined_covered,
                            property_covered,
                            unit_covered,
                        },
                    )
                    .expect("unique");
                }
                assert_eq!(set.covering_count(), 0);
                for (idx, name) in ["both_one", "both_two"].into_iter().enumerate() {
                    set.try_insert(
                        ClientPrefixes::from_contract::<&str, _>(&[], &[name]).expect("pfx"),
                        PrivateClientCoverage {
                            combined_covered: true,
                            property_covered: true,
                            unit_covered: true,
                        },
                    )
                    .expect("unique");
                    assert_eq!(set.covering_count(), idx.checked_add(1).expect("bounded"));
                }
            }
        }
    }

    mod private_client_coverage {
        mod covers_both {
            use super::super::super::PrivateClientCoverage;

            #[test]
            fn true_only_when_unit_and_property_both_covered() {
                for unit_covered in [false, true] {
                    for property_covered in [false, true] {
                        for combined_covered in [false, true] {
                            let entry = PrivateClientCoverage {
                                combined_covered,
                                property_covered,
                                unit_covered,
                            };
                            assert_eq!(entry.covers_both(), unit_covered && property_covered);
                        }
                    }
                }
            }
        }
    }

    mod tests_report {
        #![expect(
            clippy::expect_used,
            reason = "fixed test package/test names are valid and JSON serialization is infallible"
        )]
        use super::super::{TestBatchFailure, TestsReport};
        use crate::selection::TestName;
        use crate::workspace::PackageName;
        use serde_json::json;

        fn sample_failure(incomplete_tests: Option<Vec<TestName>>) -> TestBatchFailure {
            TestBatchFailure {
                incomplete_tests,
                output: "assertion failed".to_owned(),
                package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                target: "pkg".to_owned(),
                tests: 2,
            }
        }

        mod passed {
            use super::{TestsReport, sample_failure};

            #[test]
            fn true_only_when_missing_and_failures_are_both_empty() {
                let passing = TestsReport {
                    failures: Vec::new(),
                    missing: Vec::new(),
                    property_tests: 1,
                    unit_tests: 2,
                };
                assert!(passing.passed());
                assert!(
                    !TestsReport {
                        missing: vec!["missing unit tests for f".to_owned()],
                        ..passing.clone()
                    }
                    .passed()
                );
                assert!(
                    !TestsReport {
                        failures: vec![sample_failure(None)],
                        ..passing
                    }
                    .passed()
                );
            }
        }

        mod serialize {
            use super::{TestName, TestsReport, json, sample_failure};

            #[test]
            fn serializes_passing_exited_and_timed_out_reports_with_exact_wire_keys() {
                let passing = TestsReport {
                    failures: Vec::new(),
                    missing: Vec::new(),
                    property_tests: 3,
                    unit_tests: 4,
                };
                let three: usize = 3;
                let four: usize = 4;
                let two: usize = 2;
                assert_eq!(
                    serde_json::to_value(&passing).expect("serialize passing"),
                    json!({
                        "passed": true,
                        "unit_tests": four,
                        "property_tests": three,
                        "missing": [],
                        "failures": [],
                    })
                );

                let pending = TestName::try_new("tests::f::slow".to_owned()).expect("valid");
                let failing = TestsReport {
                    failures: vec![sample_failure(None), sample_failure(Some(vec![pending]))],
                    missing: vec!["missing property tests for g".to_owned()],
                    property_tests: 1,
                    unit_tests: 2,
                };
                let one: usize = 1;
                assert_eq!(
                    serde_json::to_value(&failing).expect("serialize failing"),
                    json!({
                        "passed": false,
                        "unit_tests": two,
                        "property_tests": one,
                        "missing": ["missing property tests for g"],
                        "failures": [
                            {
                                "package": "pkg",
                                "target": "pkg",
                                "tests": two,
                                "output": "assertion failed",
                            },
                            {
                                "package": "pkg",
                                "target": "pkg",
                                "tests": two,
                                "incomplete_tests": ["tests::f::slow"],
                                "output": "assertion failed",
                            },
                        ],
                    })
                );
            }
        }
    }

    mod metrics {
        //! Unit tests for `AxisCoverage`, `FunctionHit`, and `Metrics`.
        #![expect(
            clippy::expect_used,
            reason = "fixed test axis counts satisfy missed <= total"
        )]
        use super::super::{AxisCoverage, AxisCoverageError, FunctionHit, Metrics};
        use serde_json::json;

        mod is_complete {
            use super::{AxisCoverage, AxisCoverageError, FunctionHit, Metrics};

            #[test]
            fn complete_iff_all_missed_counts_are_zero() {
                assert_eq!(
                    AxisCoverage::try_new(3, 2),
                    Err(AxisCoverageError::MissedExceedsTotal)
                );
                let near_max =
                    AxisCoverage::try_new(0, usize::MAX.checked_sub(1).expect("MAX - 1"))
                        .expect("0 <= usize::MAX - 1");
                let at_max = near_max.record(true);
                assert_eq!(*at_max.total(), usize::MAX);
                assert!(at_max.is_complete());
                let missed_at_max = at_max.record(false);
                assert_eq!(*missed_at_max.total(), usize::MAX);
                assert_eq!(*missed_at_max.missed(), 1);
                assert!(!missed_at_max.is_complete());
                let all_missed_max =
                    AxisCoverage::try_new(usize::MAX, usize::MAX).expect("MAX <= MAX");
                assert_eq!(all_missed_max.record(false), all_missed_max);
                assert!(!Metrics::unobserved().is_complete());
                assert!(Metrics::unobserved().is_unobserved_empty());

                let clean = Metrics {
                    branches: AxisCoverage::try_new(0, 4).expect("0 <= 4"),
                    function: FunctionHit::Hit,
                    lines: AxisCoverage::try_new(0, 3).expect("0 <= 3"),
                    regions: AxisCoverage::try_new(0, 5).expect("0 <= 5"),
                };
                assert!(clean.is_complete());
                assert!(!clean.is_unobserved_empty());
                assert!(
                    !Metrics {
                        function: FunctionHit::Missed,
                        ..clean
                    }
                    .is_complete()
                );
                assert!(
                    !Metrics {
                        lines: AxisCoverage::try_new(1, 3).expect("1 <= 3"),
                        ..clean
                    }
                    .is_complete()
                );
                assert!(
                    !Metrics {
                        regions: AxisCoverage::try_new(1, 5).expect("1 <= 5"),
                        ..clean
                    }
                    .is_complete()
                );
                assert!(
                    !Metrics {
                        branches: AxisCoverage::try_new(1, 4).expect("1 <= 4"),
                        ..clean
                    }
                    .is_complete()
                );
            }
        }

        mod serialize {
            use super::{AxisCoverage, FunctionHit, Metrics, json};

            #[test]
            fn renders_all_four_axes() {
                let metrics = Metrics {
                    branches: AxisCoverage::try_new(1, 2).expect("1 <= 2"),
                    function: FunctionHit::Hit,
                    lines: AxisCoverage::try_new(2, 4).expect("2 <= 4"),
                    regions: AxisCoverage::try_new(3, 6).expect("3 <= 6"),
                };
                let one: usize = 1;
                let zero: usize = 0;
                let four: usize = 4;
                let two: usize = 2;
                let six: usize = 6;
                let three: usize = 3;
                assert_eq!(
                    serde_json::to_value(metrics).expect("serialize metrics"),
                    json!({
                        "functions": {"total": one, "missed": zero},
                        "lines": {"total": four, "missed": two},
                        "regions": {"total": six, "missed": three},
                        "branches": {"total": two, "missed": one},
                    })
                );
            }

            #[test]
            fn renders_missed_function_axis() {
                let one: usize = 1;
                let zero: usize = 0;
                assert_eq!(
                    serde_json::to_value(Metrics::unobserved()).expect("serialize unobserved"),
                    json!({
                        "functions": {"total": one, "missed": one},
                        "lines": {"total": zero, "missed": zero},
                        "regions": {"total": zero, "missed": zero},
                        "branches": {"total": zero, "missed": zero},
                    })
                );
            }
        }
    }

    mod strip_raw_segments {
        use super::super::strip_raw_segments;

        #[test]
        fn strips_raw_prefixes_per_segment() {
            assert_eq!(
                strip_raw_segments("a::r#type::r#fn::leaf"),
                "a::type::fn::leaf"
            );
            assert_eq!(strip_raw_segments("plain::path"), "plain::path");
            assert_eq!(strip_raw_segments(""), "");
        }
    }

    mod allowed_external_prefixes {
        use super::super::{CoverageError, allowed_external_prefixes};
        use crate::SuiteClass;
        use crate::selection::{
            ExternalShorthand, InventoryCompleteness, TargetExternalCollisions, TestPrefix,
        };

        #[test]
        #[expect(clippy::expect_used, reason = "valid test collision table")]
        fn isolates_unit_property_and_ambiguous_collisions() {
            let prefix = |raw: &str| TestPrefix::try_new(raw.to_owned()).expect("valid prefix");
            let shorthand =
                |segs: &[&str]| ExternalShorthand::from_segments(segs).expect("valid shorthand");

            let unit_canon = prefix("m::tests::f::");
            let prop_canon = prefix("m::proptests::f::");
            let short_mf = shorthand(&["m", "f"]);

            let mut collisions = TargetExternalCollisions::default();
            collisions.unit.insert(short_mf.clone());
            let unit_prefixes = allowed_external_prefixes(
                &unit_canon,
                &short_mf,
                Some(&collisions),
                SuiteClass::Unit,
            )
            .expect("unit prefixes");
            let prop_prefixes = allowed_external_prefixes(
                &prop_canon,
                &short_mf,
                Some(&collisions),
                SuiteClass::Property,
            )
            .expect("property prefixes");
            assert_eq!(unit_prefixes, vec![unit_canon.clone()]);
            assert_eq!(
                prop_prefixes,
                vec![prop_canon.clone(), short_mf.as_test_prefix().clone()]
            );
            assert_eq!(
                allowed_external_prefixes(&unit_canon, &short_mf, None, SuiteClass::Unit)
                    .expect("no collision table admits shorthand"),
                vec![unit_canon.clone(), short_mf.as_test_prefix().clone()]
            );

            // Equal shorthand and canonical do not duplicate the canonical entry.
            let same_shorthand = shorthand(&["m", "tests", "f"]);
            assert_eq!(
                allowed_external_prefixes(&unit_canon, &same_shorthand, None, SuiteClass::Unit)
                    .expect("identical shorthand deduplicated"),
                vec![unit_canon.clone()]
            );

            // Ambiguous canonical prefix fails closed immediately.
            let mut ambiguous = TargetExternalCollisions::default();
            ambiguous.ambiguous_canonicals.insert(unit_canon.clone());
            assert!(matches!(
                allowed_external_prefixes(
                    &unit_canon,
                    &short_mf,
                    Some(&ambiguous),
                    SuiteClass::Unit,
                ),
                Err(CoverageError::AmbiguousTestPrefix { canonical })
                    if canonical == "m::tests::f::"
            ));

            // Property-only collision blocks property shorthand while keeping canonical.
            let mut prop_collisions = TargetExternalCollisions::default();
            prop_collisions.property.insert(short_mf.clone());
            assert_eq!(
                allowed_external_prefixes(
                    &prop_canon,
                    &short_mf,
                    Some(&prop_collisions),
                    SuiteClass::Property,
                )
                .expect("property shorthand blocked"),
                vec![prop_canon]
            );
        }

        #[test]
        #[expect(clippy::expect_used, reason = "valid test collision table")]
        fn enforces_constructive_inventory_completeness() {
            let prefix = |raw: &str| TestPrefix::try_new(raw.to_owned()).expect("valid prefix");
            let shorthand =
                |segs: &[&str]| ExternalShorthand::from_segments(segs).expect("valid shorthand");

            // IncompleteAll disables external shorthands while permitting canonical prefixes.
            let incomplete_all = TargetExternalCollisions {
                completeness: InventoryCompleteness::IncompleteAll,
                ..TargetExternalCollisions::default()
            };
            assert_eq!(
                allowed_external_prefixes(
                    &prefix("m::tests::f::"),
                    &shorthand(&["m", "f"]),
                    Some(&incomplete_all),
                    SuiteClass::Unit,
                )
                .expect("canonical survives IncompleteAll"),
                vec![prefix("m::tests::f::")]
            );

            // Failed crate-root module (`[]`) rejects root `tests::` and `proptests::` prefixes,
            // while allowing non-root canonicals with shorthands disabled.
            let root_failed = TargetExternalCollisions {
                completeness: InventoryCompleteness::from_modules(vec![Vec::new()]),
                ..TargetExternalCollisions::default()
            };
            assert!(matches!(
                allowed_external_prefixes(
                    &prefix("tests::f::"),
                    &shorthand(&["f"]),
                    Some(&root_failed),
                    SuiteClass::Unit,
                ),
                Err(CoverageError::UnverifiablePrefixUniqueness { canonical })
                    if canonical == "tests::f::"
            ));
            assert!(matches!(
                allowed_external_prefixes(
                    &prefix("proptests::f::"),
                    &shorthand(&["f"]),
                    Some(&root_failed),
                    SuiteClass::Property,
                ),
                Err(CoverageError::UnverifiablePrefixUniqueness { canonical })
                    if canonical == "proptests::f::"
            ));
            assert_eq!(
                allowed_external_prefixes(
                    &prefix("other::tests::f::"),
                    &shorthand(&["other", "f"]),
                    Some(&root_failed),
                    SuiteClass::Unit,
                )
                .expect("non-root canonical allowed"),
                vec![prefix("other::tests::f::")]
            );

            // Failed submodule (`["ops"]`) rejects both `ops::tests::` and `ops::proptests::`.
            let mod_failed = TargetExternalCollisions {
                completeness: InventoryCompleteness::from_modules(vec![vec![String::from("ops")]]),
                ..TargetExternalCollisions::default()
            };
            assert!(matches!(
                allowed_external_prefixes(
                    &prefix("ops::proptests::f::"),
                    &shorthand(&["ops", "f"]),
                    Some(&mod_failed),
                    SuiteClass::Property,
                ),
                Err(CoverageError::UnverifiablePrefixUniqueness { canonical })
                    if canonical == "ops::proptests::f::"
            ));
        }
    }

    mod span_lines {
        #![expect(clippy::expect_used, reason = "fixed test spans are valid")]
        use super::super::{LineSpan, LineSpanError, span_lines};
        use crate::FunctionSpan;

        #[test]
        fn computes_inclusive_one_based_line_numbers() {
            assert_eq!(LineSpan::try_new(0, 1), Err(LineSpanError::InvalidRange));
            assert_eq!(LineSpan::try_new(3, 2), Err(LineSpanError::InvalidRange));
            let src = "line1\nline2\nline3\n";
            let span = FunctionSpan::new(6, 17).expect("span");
            assert_eq!(
                span_lines(src, span),
                LineSpan::try_new(2, 3).expect("2..=3")
            );
            let single = FunctionSpan::new(0, 1).expect("single");
            assert_eq!(
                span_lines(src, single),
                LineSpan::try_new(1, 1).expect("1..=1")
            );
        }
    }

    mod measure_spans {
        #![expect(
            clippy::expect_used,
            reason = "fixed test axis counts and line spans are valid"
        )]
        #![expect(
            clippy::indexing_slicing,
            reason = "test assertions verify exact output length before indexing"
        )]
        use super::super::test_support::sample_export;
        use super::super::{AxisCoverage, FunctionHit, LineSpan, Metrics, measure_spans};
        use serde_json::json;
        use std::path::Path;

        #[test]
        #[expect(
            clippy::default_numeric_fallback,
            reason = "synthetic llvm-cov JSON arrays use compact untyped integer literals"
        )]
        fn measures_multiple_spans_and_handles_missing_sections() {
            let s1_3 = LineSpan::try_new(1, 3).expect("1..=3");
            let s2_4 = LineSpan::try_new(2, 4).expect("2..=4");
            let s20_22 = LineSpan::try_new(20, 22).expect("20..=22");
            let s30_35 = LineSpan::try_new(30, 35).expect("30..=35");
            assert_eq!(
                measure_spans(&json!({}), Path::new("/a.rs"), &[]),
                Vec::new()
            );
            let missing_data = measure_spans(&json!({}), Path::new("/a.rs"), &[s1_3]);
            assert_eq!(missing_data.len(), 1);
            assert!(!missing_data[0].is_complete());

            let no_arrays = measure_spans(&json!({"data": [{}]}), Path::new("/a.rs"), &[s1_3]);
            assert_eq!(no_arrays[0].function, FunctionHit::Missed);

            let export = sample_export("/a.rs", 2, 2, 1, 1, 2);
            let measured = measure_spans(&export, Path::new("/a.rs"), &[s2_4, s20_22, s30_35]);
            assert_eq!(measured.len(), 3);
            assert_eq!(
                measured[0],
                Metrics {
                    branches: AxisCoverage::try_new(0, 2).expect("0 <= 2"),
                    function: FunctionHit::Hit,
                    lines: AxisCoverage::try_new(0, 2).expect("0 <= 2"),
                    regions: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                }
            );
            assert!(measured[0].is_complete());
            assert_eq!(measured[1].function, FunctionHit::Hit);
            assert_eq!(measured[2].function, FunctionHit::Missed);

            let missed = sample_export("/a.rs", 0, 0, 1, 0, 0);
            let measured_missed = measure_spans(&missed, Path::new("/a.rs"), &[s2_4]);
            assert_eq!(measured_missed[0].function, FunctionHit::Missed);
            assert_eq!(*measured_missed[0].regions.missed(), 1);
            assert_eq!(*measured_missed[0].branches.missed(), 1);
            assert_eq!(*measured_missed[0].lines.missed(), 1);

            // Inverted LLVM regions (start > end) or line 0 regions must be ignored, not matched.
            let inverted = json!({
                "data": [{
                    "functions": [{
                        "name": "bad",
                        "count": 1,
                        "filenames": ["/a.rs"],
                        "regions": [[9, 1, 0, 2, 1, 0, 0, 0]],
                        "branches": [[9, 1, 0, 2, 1, 1, 0, 0, 4]]
                    }]
                }]
            });
            let measured_inverted = measure_spans(&inverted, Path::new("/a.rs"), &[s2_4]);
            assert_eq!(measured_inverted[0], Metrics::unobserved());
            assert!(!measured_inverted[0].is_complete());
        }
    }

    mod run {
        #![expect(
            clippy::expect_used,
            reason = "fixed synthetic export JSON fixtures verify proc-macro span-collapse detection"
        )]
        use super::super::test_support::{
            check_end_to_end, check_external_blackbox_targets,
            check_fail_fast_stops_before_poisoned_client,
        };
        use super::super::{
            LineSpan, Metrics, TargetItem, check_proc_macro_span_collapse,
            collect_collapsed_macro_symbols, symbol_matches_identity,
        };
        use crate::FunctionSpan;
        use crate::workspace::{ExternalTestTargets, TargetKind};
        use serde_json::json;
        use std::path::Path;

        #[test]
        fn measures_public_private_and_uncovered_functions() {
            check_end_to_end(7);
        }

        #[test]
        fn fail_fast_stops_before_later_client_after_public_none() {
            check_fail_fast_stops_before_poisoned_client(7);
        }

        #[test]
        fn measures_external_blackbox_unit_and_property_test_targets() {
            check_external_blackbox_targets();
        }

        #[test]
        fn stops_scheduling_later_clients_at_public_none_under_fail_fast() {
            use super::super::{
                ClientPrefixes, FunctionIdentity, OwnerSuites, PackageName, TargetName,
                collect_client_jobs, index_file_spans,
            };

            let root = Path::new("/repo");
            let pkg = PackageName::try_new(String::from("demo")).expect("pkg");
            let tgt = TargetName::try_new(String::from("demo")).expect("tgt");
            let source = "pub fn first() {}\nfn helper() {}\npub fn shim() {}\npub fn later() {}\n";
            let span = FunctionSpan::new(0, 17).expect("span");

            let first_client =
                ClientPrefixes::from_contract::<&str, _>(&[], &["first"]).expect("first");
            let later_client =
                ClientPrefixes::from_contract::<&str, _>(&[], &["later"]).expect("later");
            let first_suites = OwnerSuites::Public(Some(first_client.clone()));
            let helper_suites = OwnerSuites::Private(vec![later_client.clone()]);
            let shim_suites = OwnerSuites::Public(None);
            let later_suites = OwnerSuites::Public(Some(later_client));

            let id_first = FunctionIdentity::try_new(String::from("first")).expect("id");
            let id_helper = FunctionIdentity::try_new(String::from("helper")).expect("id");
            let id_shim = FunctionIdentity::try_new(String::from("shim")).expect("id");
            let id_later = FunctionIdentity::try_new(String::from("later")).expect("id");

            let file = super::super::SourcePath::try_new(String::from("src/lib.rs")).expect("file");
            let make = |identity, suites| TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &file,
                identity,
                package: &pkg,
                source,
                span,
                suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            };
            let items = [
                make(&id_first, &first_suites),
                make(&id_helper, &helper_suites),
                make(&id_shim, &shim_suites),
                make(&id_later, &later_suites),
            ];
            let spans = index_file_spans(root, &items);

            let fast_jobs = collect_client_jobs(root, &spans, &items, true);
            assert_eq!(fast_jobs.len(), 1);
            assert_eq!(
                fast_jobs.first().map(|job| &job.key.prefixes),
                Some(&first_client)
            );

            let full_jobs = collect_client_jobs(root, &spans, &items, false);
            assert_eq!(full_jobs.len(), 2);
        }

        #[test]
        #[expect(
            clippy::default_numeric_fallback,
            reason = "synthetic llvm-cov JSON arrays use compact untyped integer literals"
        )]
        fn detects_proc_macro_span_collapse_on_unmatched_function() {
            let path = Path::new("/repo/crates/symbiote-babl/src/domain.rs");
            let export = json!({
                "data": [{
                    "functions": [
                        {
                            "name": "_RNvMs2o_NtCsjhl7Jbf5obo_13symbiote_babl6domainNtB6_6GitOid7is_sha1",
                            "count": 2,
                            "filenames": ["/repo/crates/symbiote-babl/src/domain.rs"],
                            "regions": [[247, 1, 247, 2, 2, 0, 0, 0]]
                        },
                        {
                            "name": "_ZN13symbiote_babl6domain6GitOid9is_sha25617h0123456789abcdefE",
                            "count": 0,
                            "filenames": ["/repo/crates/symbiote-babl/src/domain.rs"],
                            "regions": [[247, 1, 247, 2, 0, 0, 0, 0]]
                        },
                        {
                            "name": "_RNvNtCs1_4demo6normal",
                            "count": 1,
                            "filenames": ["/repo/crates/symbiote-babl/src/domain.rs"],
                            "regions": [[10, 1, 15, 2, 1, 0, 0, 0]]
                        }
                    ]
                }]
            });
            let collapsed = collect_collapsed_macro_symbols(&export, path);
            assert_eq!(collapsed.len(), 2);
            assert!(symbol_matches_identity(
                "_RNvMs2o_NtCsjhl7Jbf5obo_13symbiote_babl6domainNtB6_6GitOid7is_sha1",
                "domain::GitOid::is_sha1"
            ));
            assert!(symbol_matches_identity(
                "_RNvMNtCs9eZBR1k0TBu_10cargo_util6sha256NtB2_6Sha2566finish",
                "sha256::Sha256::finish"
            ));
            assert!(symbol_matches_identity(
                "_ZN13symbiote_babl6domain6GitOid9is_sha25617h0123456789abcdefE",
                "domain::GitOid::is_sha256"
            ));
            assert!(!symbol_matches_identity("_RNvNtCs1_4demo11a_other", "a"));
            assert!(!symbol_matches_identity(
                "_RNvNtCs1_4demoNtB0_1B3new",
                "A::new"
            ));
            assert!(symbol_matches_identity(
                "_RNvXs_NtCs1_3pkgNtB4_3BarINtNtCs2_4core7convert4FromhE4from",
                "<Bar as From<u8>>::from"
            ));
            assert!(symbol_matches_identity(
                "_RINvMs_NtCs1_3pkgNtB2_6Policy8capacityhE",
                "Policy<R>::capacity"
            ));
            assert!(!symbol_matches_identity(
                "_RNvMs1_NtCs1_4demo3Oth4open",
                "open"
            ));
            assert!(!symbol_matches_identity("_RNvNtCs1_4demo5tests1f2ok", "f"));

            let empty_suites = super::super::OwnerSuites::Public(None);
            let pkg = super::super::PackageName::try_new("symbiote-babl".to_owned()).expect("pkg");
            let tgt = super::super::TargetName::try_new("symbiote_babl".to_owned()).expect("tgt");
            let id = super::super::FunctionIdentity::try_new("domain::GitOid::is_sha1".to_owned())
                .expect("id");
            let source_file =
                super::super::SourcePath::try_new("crates/symbiote-babl/src/domain.rs".to_owned())
                    .expect("file");
            let item = TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &source_file,
                identity: &id,
                package: &pkg,
                source: "pub fn is_sha1(&self) -> bool { true }",
                span: FunctionSpan::new(0, 38).expect("valid span"),
                suites: &empty_suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            };
            let missed_empty = Metrics::unobserved();
            let target_lines = LineSpan::try_new(229, 236).expect("229..=236");
            let macro_lines = LineSpan::try_new(240, 250).expect("240..=250");
            let err =
                check_proc_macro_span_collapse(&item, target_lines, Some(missed_empty), &collapsed)
                    .expect_err("collapsed symbol outside span must fail closed");
            let rendered = err.to_string();
            assert!(rendered.contains("proc-macro span collapse"), "{rendered}");
            assert!(rendered.contains("collapsed line 247"), "{rendered}");
            assert!(matches!(
                err,
                super::super::CoverageError::ProcMacroSpanCollapse {
                    collapsed_line: 247, end_line: 236, file, identity, start_line: 229, symbol,
                } if file.as_inner() == "crates/symbiote-babl/src/domain.rs"
                    && identity == "domain::GitOid::is_sha1" && symbol.contains("GitOid7is_sha1")
            ));

            // A collapsed symbol inside the function's own line range must not trigger.
            check_proc_macro_span_collapse(&item, macro_lines, Some(missed_empty), &collapsed)
                .expect("in-span single-line function is not a macro collapse");

            // A normal missed function with no collapsed match returns Ok(()).
            check_proc_macro_span_collapse(&item, target_lines, Some(missed_empty), &[])
                .expect("normal uncovered function without collapsed symbol");
        }

        #[test]
        #[expect(
            clippy::default_numeric_fallback,
            reason = "synthetic llvm-cov JSON arrays use compact untyped integer literals"
        )]
        fn detects_proc_macro_span_collapse_on_unmapped_line_zero() {
            let path = Path::new("/repo/crates/symbiote-babl/src/domain.rs");
            let line_zero_export = json!({
                "data": [{
                    "functions": [{
                        "name": "_RNvMs2o_NtCsjhl7Jbf5obo_13symbiote_babl6domainNtB6_6GitOid7is_sha1",
                        "count": 1,
                        "filenames": ["/repo/crates/symbiote-babl/src/domain.rs"],
                        "regions": [[0, 0, 0, 0, 1, 0, 0, 0]]
                    }]
                }]
            });
            let zero_collapsed = collect_collapsed_macro_symbols(&line_zero_export, path);
            assert_eq!(zero_collapsed.len(), 1);
            let empty_suites = super::super::OwnerSuites::Public(None);
            let pkg = super::super::PackageName::try_new("symbiote-babl".to_owned()).expect("pkg");
            let tgt = super::super::TargetName::try_new("symbiote_babl".to_owned()).expect("tgt");
            let id = super::super::FunctionIdentity::try_new("domain::GitOid::is_sha1".to_owned())
                .expect("id");
            let source_file =
                super::super::SourcePath::try_new("crates/symbiote-babl/src/domain.rs".to_owned())
                    .expect("file");
            let item = TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &source_file,
                identity: &id,
                package: &pkg,
                source: "pub fn is_sha1(&self) -> bool { true }",
                span: FunctionSpan::new(0, 38).expect("valid span"),
                suites: &empty_suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            };
            let target_lines = LineSpan::try_new(229, 236).expect("229..=236");
            let zero_err = check_proc_macro_span_collapse(
                &item,
                target_lines,
                Some(Metrics::unobserved()),
                &zero_collapsed,
            )
            .expect_err("line-0 collapsed symbol must still trigger diagnostic");
            assert!(matches!(
                zero_err,
                super::super::CoverageError::ProcMacroSpanCollapse {
                    collapsed_line: 0,
                    end_line: 236,
                    file,
                    identity,
                    start_line: 229,
                    symbol,
                } if file.as_inner() == "crates/symbiote-babl/src/domain.rs"
                    && identity == "domain::GitOid::is_sha1"
                    && symbol.contains("GitOid7is_sha1")
            ));
        }

        #[test]
        fn measure_private_item_derives_all_four_client_arrays_from_five_client_shapes() {
            use super::super::{
                AxisCoverage, BTreeMap, ClientKey, ClientMetrics, ClientPrefixes, CoverageRow,
                FunctionHit, Metrics, measure_private_item,
            };
            use crate::FunctionSpan;
            use crate::selection::{FunctionIdentity, OwnerSuites};
            use crate::workspace::{
                ExternalTestTargets, PackageName, SourcePath, TargetKey, TargetKind, TargetName,
            };
            use serde_json::json;
            use std::path::Path;

            let metric = |uncovered: usize| Metrics {
                branches: AxisCoverage::try_new(uncovered, 2).expect("branches"),
                function: FunctionHit::Hit,
                lines: AxisCoverage::try_new(uncovered, 3).expect("lines"),
                regions: AxisCoverage::try_new(uncovered, 4).expect("regions"),
            };
            let complete = metric(0);
            let partial = metric(1);
            let root = Path::new("/repo");
            let file = SourcePath::try_new("src/lib.rs".to_owned()).expect("file");
            let pkg = PackageName::try_new("pkg".to_owned()).expect("pkg");
            let tgt = TargetName::try_new("pkg".to_owned()).expect("tgt");
            let id = FunctionIdentity::try_new("helper".to_owned()).expect("id");
            let specs = [
                ("both", true, true, true),
                ("unit_only", true, false, false),
                ("prop_only", false, true, false),
                ("comb_only", false, false, true),
                ("uncovered", false, false, false),
            ];
            let mut clients = Vec::new();
            let mut cache = BTreeMap::new();
            for (name, unit_ok, prop_ok, comb_ok) in specs {
                let prefixes = ClientPrefixes::from_contract::<&str, _>(&[], &[name]).expect("pfx");
                let choose = |ok: bool| Some(vec![if ok { complete } else { partial }]);
                cache.insert(
                    ClientKey {
                        file: root.join(&file),
                        prefixes: prefixes.clone(),
                        target: TargetKey::new(pkg.clone(), TargetKind::Lib, tgt.clone()),
                    },
                    ClientMetrics {
                        combined: choose(comb_ok),
                        property: (Vec::new(), choose(prop_ok)),
                        property_collapsed: Vec::new(),
                        unit: (Vec::new(), choose(unit_ok)),
                        unit_collapsed: Vec::new(),
                    },
                );
                clients.push(prefixes);
            }

            let suites = OwnerSuites::Private(clients.clone());
            let source = "fn helper() {}\n";
            let item = TargetItem {
                external_targets: ExternalTestTargets::default(),
                file: &file,
                identity: &id,
                package: &pkg,
                source,
                span: FunctionSpan::new(0, source.len()).expect("span"),
                suites: &suites,
                target_kind: TargetKind::Lib,
                target_name: &tgt,
            };

            let assert_arrays =
                |row: &CoverageRow, cov: &[&str], unit: &[&str], prop: &[&str], comb: &[&str]| {
                    let wire = serde_json::to_value(row).expect("serialize private row");
                    assert_eq!(wire.get("covering_clients"), Some(&json!(cov)));
                    assert_eq!(wire.get("unit_clients"), Some(&json!(unit)));
                    assert_eq!(wire.get("property_clients"), Some(&json!(prop)));
                    assert_eq!(wire.get("combined_clients"), Some(&json!(comb)));
                };

            let full = measure_private_item(root, &item, &clients, 0, &cache)
                .expect("measure all five client shapes");
            assert!(full.passed() && full.combined_passed());
            assert_arrays(
                &full,
                &["tests::both::"],
                &["tests::both::", "tests::unit_only::"],
                &["proptests::both::", "proptests::prop_only::"],
                &["tests::both::", "tests::comb_only::"],
            );

            let mut duplicated_reversed: Vec<_> = clients.iter().rev().cloned().collect();
            duplicated_reversed.push(clients.first().expect("first client").clone());
            let deduped = measure_private_item(root, &item, &duplicated_reversed, 0, &cache)
                .expect("measure reversed clients with duplicate prefix");
            assert_eq!(deduped, full);

            let without_both =
                measure_private_item(root, &item, clients.get(1..).expect("tail"), 0, &cache)
                    .expect("measure without full client");
            assert!(!without_both.passed() && without_both.combined_passed());
            assert_arrays(
                &without_both,
                &[],
                &["tests::unit_only::"],
                &["proptests::prop_only::"],
                &["tests::comb_only::"],
            );
        }
    }

    mod run_tests {
        #![expect(
            clippy::expect_used,
            reason = "fixed test batch fixtures are bounded below MAX_ARG_BYTES"
        )]
        use super::super::test_support::check_aggregate_tests;
        use super::super::{
            BTreeSet, MAX_ARG_BYTES, TestName, batch_test_names, completed_tests_in_output,
            hash_dir_files, package_cargo_env, verify_libtest_output,
        };
        use serde_json::json;
        use std::fs;
        use std::path::Path;

        #[test]
        fn verifies_passing_missing_and_failing_suites() {
            check_aggregate_tests(7);
        }

        #[test]
        fn qualifies_colliding_identities_and_keeps_singleton_labels() {
            use super::super::test_support::check_aggregate_collision_labels;
            check_aggregate_collision_labels("run", "solo");
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "verifies SemVer, workspace inheritance, Unicode test names, and libtest summary spoofing together"
        )]
        fn parses_semver_build_metadata_and_reconciles_libtest_summary() {
            fn lookup<'env>(env: &'env [(String, String)], key: &str) -> Option<&'env str> {
                env.iter()
                    .find(|pair| pair.0 == key)
                    .map(|pair| pair.1.as_str())
            }

            let project = json!({
                "packages": [
                    {
                        "name": "pre_meta",
                        "version": "1.2.3-rc.1+b-5",
                        "manifest_path": "/repo/a/Cargo.toml",
                        "readme": "README.md"
                    },
                    {
                        "name": "build_only",
                        "version": "1.2.3+ci.7",
                        "manifest_path": "/repo/b/Cargo.toml"
                    }
                ]
            });
            let pre_env = package_cargo_env(
                Some(&project),
                "pre_meta",
                Path::new("/repo/a/Cargo.toml"),
                Path::new("/repo/a"),
            );
            assert_eq!(lookup(&pre_env, "CARGO_PKG_VERSION_PATCH"), Some("3"));
            assert_eq!(lookup(&pre_env, "CARGO_PKG_VERSION_PRE"), Some("rc.1"));
            assert_eq!(lookup(&pre_env, "CARGO_PKG_README"), Some("README.md"));
            assert!(lookup(&pre_env, "CARGO").is_some());

            let build_env = package_cargo_env(
                Some(&project),
                "build_only",
                Path::new("/repo/b/Cargo.toml"),
                Path::new("/repo/b"),
            );
            assert_eq!(lookup(&build_env, "CARGO_PKG_VERSION_PATCH"), Some("3"));
            assert_eq!(lookup(&build_env, "CARGO_PKG_VERSION_PRE"), Some(""));

            let tn = |raw: &str| TestName::try_new(raw.to_owned()).expect("valid test name");
            let one = tn("a::tests::f::one");
            let two = tn("a::tests::f::two");
            let prop_ok = tn("proptests::f::ok");
            let unit_ok = tn("tests::f::ok");
            let unit_ignored = tn("tests::f::ignored");
            let unit_fails = tn("tests::f::fails");

            let spoofed_failures_block = "\
running 2 tests
test a::tests::f::one ... ok
test a::tests::f::two ... ignored, note

failures:
    a::tests::f::two

successes:

successes:
    a::tests::f::one

test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
            let completed = completed_tests_in_output(spoofed_failures_block, &[&one, &two]);
            assert_eq!(completed, BTreeSet::from([&one]));

            // Fabricated `successes:` block printed inside a failing test's captured output must not spoof counts.
            let fabricated_successes_in_failure = "\
running 3 tests
test proptests::f::ok ... ok
test tests::f::ignored ... ignored
test tests::f::fails ... FAILED

successes:

successes:
    proptests::f::ok

failures:

---- tests::f::fails stdout ----

successes:
    proptests::f::ok
    tests::f::ignored

failures:
    tests::f::fails

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
            let completed_strict = completed_tests_in_output(
                fabricated_successes_in_failure,
                &[&prop_ok, &unit_ignored, &unit_fails],
            );
            assert_eq!(completed_strict, BTreeSet::from([&prop_ok, &unit_fails]));

            // Triple newline before `successes:` (emitted when a passing test prints stdout ending in `\n`)
            // and partial serial output (`... hiok`) must both be parsed accurately.
            let triple_newline_successes = "\
running 2 tests
test proptests::f::ok ... ok
test tests::f::ok ... ok

successes:

---- tests::f::ok stdout ----
hello


successes:
    proptests::f::ok
    tests::f::ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
            assert_eq!(
                completed_tests_in_output(triple_newline_successes, &[&prop_ok, &unit_ok]),
                BTreeSet::from([&prop_ok, &unit_ok])
            );
            assert_eq!(
                completed_tests_in_output(
                    "running 2 tests\ntest a::tests::f::one ... hiok\n",
                    &[&one, &two],
                ),
                BTreeSet::from([&one])
            );

            // Unicode UAX #31 combining identifiers (`q\u{0301}`) and edition-2015 keywords (`try`) are valid test names.
            assert_eq!(
                TestName::try_new("tests::f::q\u{0301}".to_owned())
                    .expect("combining Unicode identifier")
                    .as_inner(),
                "tests::f::q\u{0301}"
            );
            assert_eq!(
                TestName::try_new("tests::r#type::case_1".to_owned())
                    .expect("raw identifier segment")
                    .as_inner(),
                "tests::r#type::case_1"
            );
            assert_eq!(
                TestName::try_new("f::try".to_owned())
                    .expect("edition-2015 keyword")
                    .as_inner(),
                "f::try"
            );
            let _bad_name = TestName::try_new("tests::f::bad name".to_owned())
                .expect_err("whitespace in test name must be rejected");

            // Workspace-inherited manifest fields (`version.workspace = true`) resolve for both nested members
            // and non-virtual root workspace manifests when metadata is absent.
            let ws_temp = tempfile::tempdir().expect("tempdir");
            let ws_root = ws_temp.path();
            fs::create_dir_all(ws_root.join("member")).expect("member dir");
            let root_manifest = ws_root.join("Cargo.toml");
            fs::write(
                &root_manifest,
                "[workspace]\nmembers = [\"member\"]\n[workspace.package]\nversion = \"2.4.6\"\nlicense = \"MIT\"\n[package]\nname = \"root_pkg\"\nversion.workspace = true\nlicense.workspace = true\n",
            )
            .expect("workspace Cargo.toml");
            let member_manifest = ws_root.join("member/Cargo.toml");
            fs::write(
                &member_manifest,
                "[package]\nname = \"member\"\nversion.workspace = true\nlicense.workspace = true\n",
            )
            .expect("member Cargo.toml");
            let ws_env =
                package_cargo_env(None, "member", &member_manifest, &ws_root.join("member"));
            assert_eq!(lookup(&ws_env, "CARGO_PKG_VERSION"), Some("2.4.6"));
            assert_eq!(lookup(&ws_env, "CARGO_PKG_VERSION_MAJOR"), Some("2"));
            assert_eq!(lookup(&ws_env, "CARGO_PKG_LICENSE"), Some("MIT"));
            let root_env = package_cargo_env(None, "root_pkg", &root_manifest, ws_root);
            assert_eq!(lookup(&root_env, "CARGO_PKG_VERSION"), Some("2.4.6"));
            assert_eq!(lookup(&root_env, "CARGO_PKG_LICENSE"), Some("MIT"));
        }

        #[test]
        fn hashes_ten_thousand_files_without_pipe_deadlock() {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path();
            let out_dir = root.join("out");
            fs::create_dir_all(&out_dir).expect("out dir");
            let count: usize = 10_000;
            for idx in 0..count {
                fs::write(out_dir.join(format!("f_{idx:05}.txt")), "x").expect("write file");
            }
            let expected =
                super::super::hash_file(root, &out_dir.join("f_00000.txt")).expect("single hash");
            let hashes = hash_dir_files(root, &out_dir).expect("batched hash without deadlock");
            assert_eq!(hashes.len(), count);
            assert!(hashes.values().all(|oid| oid == &expected));
        }

        #[test]
        fn partitions_batches_and_verifies_libtest_output() {
            let tn = |raw: &str| TestName::try_new(raw.to_owned()).expect("valid test name");
            let count: usize = 1_200;
            let names: BTreeSet<TestName> = (0..count)
                .map(|idx| {
                    tn(&format!(
                        "module::tests::owner::case_{idx:04}_{}",
                        "x".repeat(64)
                    ))
                })
                .collect();
            let batches = batch_test_names(&names).expect("valid batches");
            assert!(batches.len() > 1);
            for batch in &batches {
                let bytes: usize = batch
                    .iter()
                    .map(|name| name.as_inner().len().wrapping_add(1))
                    .sum();
                assert!(bytes <= MAX_ARG_BYTES);
            }
            let flattened: BTreeSet<TestName> = batches.into_iter().flatten().cloned().collect();
            assert_eq!(flattened, names);

            let oversized = BTreeSet::from([tn(&"x".repeat(MAX_ARG_BYTES))]);
            let err = batch_test_names(&oversized).expect_err("oversized test name rejected");
            assert!(matches!(
                err,
                super::super::CoverageError::OversizedTestName {
                    bytes,
                    max_bytes,
                    name,
                } if bytes == MAX_ARG_BYTES.wrapping_add(1)
                    && max_bytes == MAX_ARG_BYTES
                    && name.len() == MAX_ARG_BYTES
            ));

            let one = tn("a::tests::f::one");
            let two = tn("a::tests::f::two");
            let ok = "\
running 2 tests
hitest a::tests::f::one ... ok
test a::tests::f::two - should panic ... ok

successes:

successes:
    a::tests::f::one
    a::tests::f::two

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 0.00s
";
            assert!(verify_libtest_output(ok, &[&one, &two]));
            let spoofed_ignore = "\
running 2 tests
test a::tests::f::one ... ignored, saved transcript
test a::tests::f::one ... ok
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured;
test a::tests::f::two ... ok

successes:

successes:
    a::tests::f::two

test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
            assert!(!verify_libtest_output(spoofed_ignore, &[&one, &two]));
            let missing_line = "\
running 1 test
test a::tests::f::one ... ok

successes:

successes:
    a::tests::f::one

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
            assert!(!verify_libtest_output(missing_line, &[&one, &two]));
        }
    }

    mod coverage_error {
        #[test]
        fn displays_context_and_source_chain_without_duplication() {
            use super::super::CoverageError;
            use core::error::Error as _;
            use std::io;
            use std::path::PathBuf;

            let meta = CoverageError::FileMetadata {
                path: PathBuf::from("target/out/stamp"),
                source: io::Error::new(io::ErrorKind::NotFound, "missing stamp"),
            };
            assert_eq!(meta.to_string(), "reading metadata for target/out/stamp");
            assert!(meta.source().is_some());
            assert_eq!(
                crate::format_error_chain(&meta),
                "reading metadata for target/out/stamp: missing stamp"
            );

            let mtime = CoverageError::FileMtime {
                path: PathBuf::from("target/out/stamp"),
                source: io::Error::new(io::ErrorKind::Unsupported, "no mtime"),
            };
            assert_eq!(mtime.to_string(), "reading mtime for target/out/stamp");
            assert_eq!(
                crate::format_error_chain(&mtime),
                "reading mtime for target/out/stamp: no mtime"
            );

            assert_eq!(
                CoverageError::MissingCachedClientMetrics { public: true }.to_string(),
                "missing cached public client coverage metrics"
            );
            assert_eq!(
                CoverageError::MissingCachedClientMetrics { public: false }.to_string(),
                "missing cached private client coverage metrics"
            );
            assert_eq!(
                CoverageError::MissingBuiltBinary {
                    role: super::super::BinaryRole::ExternalTest,
                }
                .to_string(),
                "missing built external test binary"
            );
            assert_eq!(
                CoverageError::TestBuildFailed {
                    detail: String::from("compile error"),
                    kind: super::super::TestBuildKind::Plain,
                    package: String::from("demo"),
                    target: String::from("demo"),
                }
                .to_string(),
                "test build failed for demo/demo: compile error"
            );
            assert_eq!(
                CoverageError::TestBuildFailed {
                    detail: String::from("compile error"),
                    kind: super::super::TestBuildKind::Instrumented,
                    package: String::from("demo"),
                    target: String::from("demo"),
                }
                .to_string(),
                "instrumented build failed for demo/demo: compile error"
            );
            assert_eq!(
                CoverageError::TestBuildFailed {
                    detail: String::from("requires rustc 1.90"),
                    kind: super::super::TestBuildKind::InstrumentedMsrvMismatch(String::from(
                        "nightly-2026-01-01"
                    )),
                    package: String::from("demo"),
                    target: String::from("demo"),
                }
                .to_string(),
                "instrumented build failed for demo/demo (coverage toolchain `nightly-2026-01-01` is older than workspace MSRV; set RTI_COVERAGE_TOOLCHAIN to a compatible nightly): requires rustc 1.90"
            );

            let rerun = CoverageError::RerunInputResolve {
                path: PathBuf::from("assets/schema.json"),
                source: io::Error::new(io::ErrorKind::NotFound, "missing asset"),
            };
            assert_eq!(
                rerun.to_string(),
                "cannot resolve rerun-if-changed input assets/schema.json"
            );
            assert_eq!(
                crate::format_error_chain(&rerun),
                "cannot resolve rerun-if-changed input assets/schema.json: missing asset"
            );
        }
    }

    mod out_dir_validation {
        #![expect(
            clippy::expect_used,
            reason = "test fixture paths and git setup are deterministic"
        )]
        use super::super::{
            BTreeMap, BuildScriptMarker, BuildScriptStamp, CoverageError, PreOutDirState,
            VerifiedArtifactCache, collect_existing_build_out_dirs, file_mtime_nanos,
            hash_dir_files, out_dir_producer_reran, snapshot_cached_out_dir_state,
            validate_local_artifacts,
        };
        use crate::checkout::Checkout;
        use serde_json::{Value, json};
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::process::Command;

        fn git(root: &Path, args: &[&str]) {
            let status = Command::new("git")
                .current_dir(root)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        }

        fn build_fixture() -> (
            tempfile::TempDir,
            Checkout,
            PathBuf,
            PathBuf,
            PathBuf,
            PathBuf,
            Vec<Value>,
        ) {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path();
            fs::create_dir_all(root.join("src")).expect("src");
            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            )
            .expect("Cargo.toml");
            fs::write(root.join("src/lib.rs"), "pub fn ok() -> u8 { 1 }\n").expect("lib.rs");
            fs::write(root.join(".gitignore"), "/target/\n").expect(".gitignore");
            git(root, &["init", "-q"]);
            git(root, &["config", "user.email", "test@example.com"]);
            git(root, &["config", "user.name", "Test"]);
            git(root, &["add", "."]);
            git(root, &["commit", "-q", "-m", "init"]);

            let target = root.join("target");
            let deps_dir = target.join("debug/deps");
            fs::create_dir_all(&deps_dir).expect("deps_dir");
            let rlib = deps_dir.join("libdemo-0123456789abcdef.rlib");
            let depfile = deps_dir.join("demo-0123456789abcdef.d");
            fs::write(&rlib, b"rlib").expect("rlib");
            let canon_rlib = rlib.canonicalize().expect("canon rlib");
            let canon_lib_rs = root.join("src/lib.rs").canonicalize().expect("canon lib");
            let canon_depfile = deps_dir
                .canonicalize()
                .expect("canon deps")
                .join("demo-0123456789abcdef.d");
            fs::write(
                &depfile,
                format!("{}: {}\n", canon_depfile.display(), canon_lib_rs.display()),
            )
            .expect("depfile");
            let build_dir = target.join("debug/build/demo-1234");
            let out_dir = build_dir.join("out");
            fs::create_dir_all(&out_dir).expect("out_dir");
            let build_output = build_dir.join("output");
            fs::write(&build_output, "").expect("build output");
            let generated = out_dir.join("generated.rs");
            fs::write(&generated, "const X: u8 = 1;\n").expect("generated");

            let canon_out = out_dir.canonicalize().expect("canon out");
            let canon_gen = generated.canonicalize().expect("canon gen");
            let manifest = root.join("Cargo.toml").canonicalize().expect("manifest");
            let checkout = Checkout::capture(root, &target, &[]).expect("checkout");
            let records = vec![
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "path+file:///demo#0.1.0",
                    "manifest_path": manifest.to_string_lossy(),
                    "target": {"kind": ["lib"], "name": "demo"},
                    "filenames": [canon_rlib.to_string_lossy()],
                    "fresh": false,
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "path+file:///demo#0.1.0",
                    "out_dir": canon_out.to_string_lossy(),
                }),
            ];
            (
                temp, checkout, target, build_dir, canon_out, canon_gen, records,
            )
        }

        #[test]
        fn producer_rerun_rejects_missing_unchanged_and_marker_fallback_timestamps() {
            let run_stamp = |mtime_nanos| BuildScriptStamp {
                marker: Some(BuildScriptMarker::RunInvokedTimestamp),
                mtime_nanos,
            };
            let output_stamp = |mtime_nanos| BuildScriptStamp {
                marker: Some(BuildScriptMarker::Output),
                mtime_nanos,
            };
            let legacy_stamp = |mtime_nanos| BuildScriptStamp {
                marker: None,
                mtime_nanos,
            };
            assert!(!out_dir_producer_reran(None, None));
            assert!(!out_dir_producer_reran(Some(run_stamp(10)), None));
            assert!(!out_dir_producer_reran(
                Some(run_stamp(10)),
                Some(run_stamp(10))
            ));
            assert!(out_dir_producer_reran(
                Some(run_stamp(10)),
                Some(run_stamp(20))
            ));
            assert!(out_dir_producer_reran(None, Some(run_stamp(10))));
            // Switching from invoked.timestamp to fallback output never counts as a rerun.
            assert!(!out_dir_producer_reran(
                Some(run_stamp(20)),
                Some(output_stamp(10))
            ));
            assert!(!out_dir_producer_reran(
                Some(legacy_stamp(10)),
                Some(output_stamp(20))
            ));
        }

        #[test]
        fn detects_tampering_without_invoked_timestamp_sentinel() {
            let (temp, checkout, target, build_dir, canon_out, canon_gen, records) =
                build_fixture();
            let root = temp.path();

            // Initial non-fresh build stamps OUT_DIR into typed `out_dirs` with Some(stamp).
            let (dirs, stale) =
                validate_local_artifacts(&checkout, &target, &records, &BTreeMap::new())
                    .expect("initial validate");
            assert_eq!(dirs, vec![canon_out.clone()]);
            assert_eq!(stale, Vec::<PathBuf>::new());

            // Untouched rerun passes cleanly with matching stamp.
            let pre_clean = snapshot_cached_out_dir_state(root, &target).expect("pre clean");
            let snapshot = pre_clean.get(&canon_out).expect("cached out_dir state");
            assert_eq!(
                snapshot.invoked_stamp.and_then(|stamp| stamp.marker),
                Some(BuildScriptMarker::Output)
            );
            assert!(!snapshot.tampered_before_build);
            let (_, stale_clean) =
                validate_local_artifacts(&checkout, &target, &records, &pre_clean)
                    .expect("clean validate");
            assert_eq!(stale_clean, Vec::<PathBuf>::new());

            // Tampering OUT_DIR while stamp stays unchanged marks OUT_DIR stale and evicts cache.
            fs::write(&canon_gen, "const X: u8 = 2;\n").expect("tamper");
            let mut mid_build_pre = BTreeMap::new();
            mid_build_pre.insert(
                canon_out.clone(),
                PreOutDirState {
                    invoked_stamp: snapshot.invoked_stamp,
                    tampered_before_build: false,
                },
            );
            let (_, stale_tampered) =
                validate_local_artifacts(&checkout, &target, &records, &mid_build_pre)
                    .expect("tampered validate");
            assert!(
                stale_tampered.contains(&canon_gen),
                "tampered OUT_DIR file must be marked stale: {stale_tampered:?}"
            );
            let cache_raw =
                fs::read_to_string(target.join(".rti-verified-artifacts.json")).expect("cache");
            let cache: VerifiedArtifactCache = serde_json::from_str(&cache_raw).expect("parse");
            assert!(!cache.out_dirs.contains_key(&canon_out));

            // Deleting invoked.timestamp so lookup falls back to older `output` must NOT look like a rerun.
            let run_dir = build_dir.join("run");
            fs::create_dir_all(&run_dir).expect("run_dir");
            let invoked = run_dir.join("invoked.timestamp");
            fs::write(&invoked, "1").expect("invoked.timestamp");
            let (_, stale_with_invoked) =
                validate_local_artifacts(&checkout, &target, &records, &BTreeMap::new())
                    .expect("stamp invoked");
            assert_eq!(stale_with_invoked, Vec::<PathBuf>::new());
            let pre_invoked = snapshot_cached_out_dir_state(root, &target).expect("pre invoked");
            assert_eq!(
                pre_invoked
                    .get(&canon_out)
                    .and_then(|entry| entry.invoked_stamp)
                    .and_then(|stamp| stamp.marker),
                Some(BuildScriptMarker::RunInvokedTimestamp)
            );
            fs::remove_file(&invoked).expect("remove invoked.timestamp");
            fs::write(&canon_gen, "const X: u8 = 3;\n").expect("tamper during fallback");
            let (_, stale_fallback) =
                validate_local_artifacts(&checkout, &target, &records, &pre_invoked)
                    .expect("fallback validate");
            assert!(
                stale_fallback.contains(&canon_gen),
                "deleting invoked.timestamp and tampering OUT_DIR must not masquerade as rerun: {stale_fallback:?}"
            );

            // Re-stamp and remove build output marker before snapshot: pre-build snapshot reports None + tampered.
            let (_, stale_restamp) =
                validate_local_artifacts(&checkout, &target, &records, &BTreeMap::new())
                    .expect("restamp");
            assert_eq!(stale_restamp, Vec::<PathBuf>::new());
            fs::remove_file(build_dir.join("output")).expect("remove output");
            let pre_missing = snapshot_cached_out_dir_state(root, &target).expect("pre missing");
            let missing_snapshot = pre_missing.get(&canon_out).expect("missing snapshot");
            assert_eq!(missing_snapshot.invoked_stamp, None);
            assert!(missing_snapshot.tampered_before_build);
        }

        #[test]
        fn migrates_legacy_out_dir_cache_entry_and_detects_tampering() {
            let (temp, checkout, target, build_dir, canon_out, canon_gen, records) =
                build_fixture();
            let root = temp.path();

            // Write a legacy pre-upgrade cache storing `out_dir:<path>` and a legacy depfile entry inside `entries`.
            let original_files = hash_dir_files(root, &canon_out).expect("original files");
            let mtime_nanos = file_mtime_nanos(&build_dir.join("output")).expect("output mtime");
            let legacy_json = json!({
                "entries": {
                    format!("out_dir:{}", canon_out.display()): {
                        "inputs": original_files,
                        "mtime_nanos": mtime_nanos,
                        "outputs": {}
                    },
                    "legacy/dep.d": {
                        "inputs": {
                            "rerun-missing:/gone": "missing"
                        },
                        "mtime_nanos": mtime_nanos,
                        "outputs": {}
                    }
                }
            });
            fs::write(
                target.join(".rti-verified-artifacts.json"),
                serde_json::to_vec(&legacy_json).expect("encode legacy cache"),
            )
            .expect("write legacy cache");

            // Tamper the generated file before the upgraded binary runs.
            fs::write(&canon_gen, "const X: u8 = 99;\n").expect("tamper legacy out_dir");
            let pre_legacy = snapshot_cached_out_dir_state(root, &target).expect("pre legacy");
            assert!(
                pre_legacy
                    .get(&canon_out)
                    .expect("migrated out_dir state")
                    .tampered_before_build
            );
            let (_, stale) = validate_local_artifacts(&checkout, &target, &records, &pre_legacy)
                .expect("validate upgraded cache");
            assert!(
                stale.contains(&canon_gen),
                "tampered OUT_DIR under legacy cache must be flagged stale: {stale:?}"
            );
            let persisted: VerifiedArtifactCache = serde_json::from_str(
                &fs::read_to_string(target.join(".rti-verified-artifacts.json")).expect("read"),
            )
            .expect("parse");
            assert!(
                persisted
                    .entries
                    .keys()
                    .all(|key| !key.starts_with("out_dir:")),
                "legacy out_dir keys must be pruned from entries"
            );
        }

        #[test]
        fn evicts_legacy_invoked_timestamp_and_propagates_discovery_errors() {
            let (temp, checkout, target, build_dir, canon_out, canon_gen, records) =
                build_fixture();
            let root = temp.path();

            // Place a legacy `<build_dir>/invoked.timestamp` marker alongside `output`.
            let legacy_invoked = build_dir.join("invoked.timestamp");
            fs::write(&legacy_invoked, b"ts").expect("write invoked.timestamp");
            let canon_invoked = legacy_invoked.canonicalize().expect("canon invoked");

            // Unattested pre-existing OUT_DIR must evict both generated files and `invoked.timestamp`.
            let pre_state = snapshot_cached_out_dir_state(root, &target).expect("pre snapshot");
            assert!(
                pre_state
                    .get(&canon_out)
                    .expect("unattested out_dir")
                    .tampered_before_build
            );
            let (_, stale) = validate_local_artifacts(&checkout, &target, &records, &pre_state)
                .expect("validate unattested");
            assert!(stale.contains(&canon_gen));
            assert!(
                stale.contains(&canon_invoked),
                "legacy invoked.timestamp must be evicted: {stale:?}"
            );

            // After evicting all queued stale files, the retry snapshot must not re-flag the emptied OUT_DIR.
            for path in stale {
                fs::remove_file(path).expect("remove evicted stale artifact");
            }
            let retry_state = snapshot_cached_out_dir_state(root, &target).expect("retry snapshot");
            assert!(
                retry_state
                    .get(&canon_out)
                    .is_none_or(|state| !state.tampered_before_build),
                "emptied OUT_DIR must not be flagged tampered before retry rebuild"
            );

            // Missing target directory is allowed and returns no discovered OUT_DIRs.
            assert_eq!(
                collect_existing_build_out_dirs(&root.join("nonexistent-target"))
                    .expect("missing target returns empty"),
                Vec::<PathBuf>::new()
            );

            // Unexpected discovery I/O failures must propagate instead of failing open.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;

                let build_root = target.join("debug/build");
                let saved = fs::metadata(&build_root)
                    .expect("build root metadata")
                    .permissions();
                fs::set_permissions(&build_root, fs::Permissions::from_mode(0o000))
                    .expect("chmod 000");
                let err = collect_existing_build_out_dirs(&target);
                fs::set_permissions(&build_root, saved).expect("restore permissions");
                assert!(
                    matches!(err, Err(CoverageError::Io(_))),
                    "unreadable build directory must fail closed, got {err:?}"
                );

                // An unreadable, markerless, uncached `out/` directory must also fail closed
                // instead of looking empty inside `snapshot_cached_out_dir_state`.
                let saved_out = fs::metadata(&canon_out)
                    .expect("out dir metadata")
                    .permissions();
                fs::set_permissions(&canon_out, fs::Permissions::from_mode(0o000))
                    .expect("chmod 000 out");
                let out_err = snapshot_cached_out_dir_state(root, &target).err();
                fs::set_permissions(&canon_out, saved_out).expect("restore out permissions");
                assert!(
                    matches!(out_err, Some(CoverageError::Io(_))),
                    "unreadable out directory must fail closed, got {out_err:?}"
                );
            }
        }

        #[test]
        fn invalidates_preexisting_unattested_and_corrupt_out_dir_caches() {
            let (temp, checkout, target, _build_dir, canon_out, canon_gen, records) =
                build_fixture();
            let root = temp.path();

            // Simulate a mixed-version overwrite: cache exists without `canon_out` while `canon_out`
            // already exists on disk with tampered contents and a non-fresh build script preserves it.
            fs::write(
                target.join(".rti-verified-artifacts.json"),
                serde_json::to_vec(&VerifiedArtifactCache::default()).expect("empty cache"),
            )
            .expect("write cache");
            fs::write(&canon_gen, "const X: u8 = 77;\n").expect("tamper unattested out_dir");
            let pre_unattested =
                snapshot_cached_out_dir_state(root, &target).expect("pre unattested");
            assert!(
                pre_unattested
                    .get(&canon_out)
                    .expect("existing out_dir must be detected")
                    .tampered_before_build
            );
            let (_, stale_unattested) =
                validate_local_artifacts(&checkout, &target, &records, &pre_unattested)
                    .expect("validate unattested");
            assert!(
                stale_unattested.contains(&canon_gen),
                "unattested pre-existing OUT_DIR must be invalidated: {stale_unattested:?}"
            );

            // Corrupt JSON cache must also force invalidation instead of stamping tampered files.
            fs::write(
                target.join(".rti-verified-artifacts.json"),
                "{not valid json",
            )
            .expect("write corrupt cache");
            let (_, stale_corrupt) =
                validate_local_artifacts(&checkout, &target, &records, &BTreeMap::new())
                    .expect("validate corrupt");
            assert!(
                stale_corrupt.contains(&canon_gen),
                "corrupt cache must invalidate OUT_DIR: {stale_corrupt:?}"
            );

            // Modern two-level Cargo layout `build/<pkg>/<hash>/out` must also be detected.
            let nested_out = target.join("debug/build/demo/0123456789abcdef/out");
            fs::create_dir_all(&nested_out).expect("nested out");
            fs::write(nested_out.join("nested.rs"), "const Y: u8 = 1;\n").expect("nested.rs");
            let canon_nested = nested_out.canonicalize().expect("canon nested");
            fs::write(
                target.join(".rti-verified-artifacts.json"),
                serde_json::to_vec(&VerifiedArtifactCache::default()).expect("empty cache"),
            )
            .expect("reset cache");
            let pre_nested = snapshot_cached_out_dir_state(root, &target).expect("pre nested");
            assert!(
                pre_nested
                    .get(&canon_nested)
                    .expect("two-level build/<pkg>/<hash>/out must be discovered")
                    .tampered_before_build
            );

            // Malformed non-hex digest inside a legacy `out_dir:` entry must also fail closed.
            let one_mtime: u64 = 1;
            let bad_legacy_digest = json!({
                "entries": {
                    format!("out_dir:{}", canon_out.display()): {
                        "inputs": { "generated.rs": "not-a-hex-oid" },
                        "mtime_nanos": one_mtime
                    }
                }
            });
            fs::write(
                target.join(".rti-verified-artifacts.json"),
                serde_json::to_vec(&bad_legacy_digest).expect("encode bad legacy digest"),
            )
            .expect("write bad legacy digest");
            let (_, stale_bad_digest) =
                validate_local_artifacts(&checkout, &target, &records, &BTreeMap::new())
                    .expect("validate bad legacy digest");
            assert!(
                stale_bad_digest.contains(&canon_gen),
                "malformed legacy out_dir digest must invalidate OUT_DIR: {stale_bad_digest:?}"
            );
        }

        #[test]
        fn separates_compiler_inputs_from_manifest_and_rerun_keys() {
            let (temp, _initial_checkout, target, _build_dir, canon_out, _canon_gen, mut records) =
                build_fixture();
            let root = temp.path();

            // Add a real tracked source input literally named `manifest:Cargo.toml` to the depfile.
            let colliding = root.join("manifest:Cargo.toml");
            fs::write(&colliding, "version-1\n").expect("write colliding input");
            git(root, &["add", "manifest:Cargo.toml"]);
            git(root, &["commit", "-q", "-m", "add colliding input"]);

            let deps_dir = target.join("debug/deps");
            let depfile = deps_dir.join("demo-0123456789abcdef.d");
            let canon_depfile = depfile.canonicalize().expect("canon depfile");
            let canon_lib_rs = root.join("src/lib.rs").canonicalize().expect("canon lib");
            let canon_colliding = colliding.canonicalize().expect("canon colliding");
            fs::write(
                &depfile,
                format!(
                    "{}: {} {}\n",
                    canon_depfile.display(),
                    canon_lib_rs.display(),
                    canon_colliding.display(),
                ),
            )
            .expect("depfile");

            // Stamp initial build with version-1 of `manifest:Cargo.toml`.
            let checkout_v1 = Checkout::capture(root, &target, &[]).expect("checkout v1");
            let (_, stale_v1) =
                validate_local_artifacts(&checkout_v1, &target, &records, &BTreeMap::new())
                    .expect("validate v1");
            assert_eq!(stale_v1, Vec::<PathBuf>::new());

            // Modify `manifest:Cargo.toml` while Cargo reports `fresh: true` with unchanged depfile mtime.
            fs::write(&colliding, "version-2\n").expect("update colliding input");
            let checkout_v2 = Checkout::capture(root, &target, &[]).expect("checkout v2");
            let pre_v2 = snapshot_cached_out_dir_state(root, &target).expect("pre v2");
            if let Some(first) = records.first_mut()
                && let Some(obj) = first.as_object_mut()
            {
                let _prev = obj.insert(String::from("fresh"), json!(true));
            }
            let (_, stale_v2) = validate_local_artifacts(&checkout_v2, &target, &records, &pre_v2)
                .expect("validate v2");
            assert!(
                stale_v2.contains(&canon_depfile),
                "changed `manifest:Cargo.toml` input must invalidate fresh artifact: {stale_v2:?}"
            );
            assert!(!stale_v2.contains(&canon_out));
        }
    }

    mod binary_role {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::coverage::BinaryRole;

                    #[test]
                    fn renders_exact_description_for_every_binary_role() {
                        let expected = [
                            (BinaryRole::CompiledTest, "compiled test binary"),
                            (
                                BinaryRole::CoverageClient,
                                "instrumented binary for coverage client",
                            ),
                            (BinaryRole::ExternalTest, "built external test binary"),
                            (
                                BinaryRole::LlvmCovExport,
                                "instrumented binary for llvm-cov export",
                            ),
                            (BinaryRole::ProductionTest, "built production test binary"),
                        ];
                        for (role, label) in expected {
                            assert_eq!(role.to_string(), label);
                        }
                    }
                }
            }
        }
    }

    mod bin_exe_env {
        #![expect(
            clippy::expect_used,
            reason = "fixed package ID satisfies PackageId invariant"
        )]
        use super::super::bin_exe_env;
        use crate::execution::PackageId;
        use serde_json::json;

        #[test]
        fn collects_non_test_binary_executables_for_matching_package() {
            let pkg = PackageId::try_new(String::from("demo-pkg")).expect("valid pkg id");
            let records = vec![
                json!({
                    "reason": "build-script-executed",
                    "package_id": "demo-pkg",
                    "profile": { "test": false },
                    "target": { "kind": ["bin"], "name": "wrong-reason" },
                    "executable": "/target/debug/wrong-reason",
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "demo-pkg",
                    "profile": { "test": false },
                    "target": { "kind": ["bin"], "name": "cli" },
                    "executable": "/target/debug/cli",
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "demo-pkg",
                    "profile": { "test": false },
                    "target": { "kind": ["bin"], "name": "no-exe" },
                    "executable": null,
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "demo-pkg",
                    "profile": { "test": false },
                    "target": { "kind": ["bin"] },
                    "executable": "/target/debug/nameless",
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "demo-pkg",
                    "profile": { "test": false },
                    "target": { "kind": ["lib"], "name": "demo" },
                    "executable": "/target/debug/libdemo.rlib",
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "demo-pkg",
                    "profile": { "test": true },
                    "target": { "kind": ["bin"], "name": "cli" },
                    "executable": "/target/debug/deps/cli-test",
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "other-pkg",
                    "profile": { "test": false },
                    "target": { "kind": ["bin"], "name": "other" },
                    "executable": "/target/debug/other",
                }),
            ];
            assert_eq!(bin_exe_env(&records, None), Vec::new());
            assert_eq!(
                bin_exe_env(&records, Some(&pkg)),
                vec![(
                    String::from("CARGO_BIN_EXE_cli"),
                    String::from("/target/debug/cli"),
                )]
            );
        }
    }

    mod build_script_env {
        #![expect(
            clippy::expect_used,
            reason = "fixed package ID satisfies PackageId invariant"
        )]
        use super::super::build_script_env;
        use crate::execution::PackageId;
        use serde_json::json;

        #[test]
        fn extracts_env_pairs_only_for_matching_package() {
            let pkg = PackageId::try_new(String::from("demo-pkg")).expect("valid pkg id");
            let records = vec![
                json!({
                    "reason": "build-script-executed",
                    "package_id": "demo-pkg",
                    "env": [["KEY_A", "val_a"], ["MALFORMED"], ["NUM_VAL", false], "not-array"],
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "demo-pkg",
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "other-pkg",
                    "env": [["KEY_B", "val_b"]],
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "demo-pkg",
                    "env": [["WRONG_REASON", "ignored"]],
                }),
            ];
            assert_eq!(build_script_env(&records, None), Vec::new());
            assert_eq!(
                build_script_env(&records, Some(&pkg)),
                vec![(String::from("KEY_A"), String::from("val_a"))]
            );
        }
    }

    mod build_script_linked_paths {
        #![expect(
            clippy::expect_used,
            reason = "temporary target directory setup must succeed"
        )]
        use super::super::build_script_linked_paths;
        use serde_json::json;
        use std::fs;
        use std::path::PathBuf;

        #[test]
        fn keeps_deduplicated_canonical_paths_inside_target_dir() {
            let dir = tempfile::tempdir().expect("tempdir");
            let target = dir.path().join("target");
            let missing_target = dir.path().join("missing-target");
            let native_dir = target.join("debug/build/demo/out/native_lib");
            let bare_dir = target.join("debug/build/demo/out/bare_lib");
            let missing_linked = target.join("debug/build/demo/out/absent");
            let ignored_dir = target.join("debug/build/other/out/lib");
            let outside_dir = dir.path().join("external");
            fs::create_dir_all(&native_dir).expect("native dir");
            fs::create_dir_all(&bare_dir).expect("bare dir");
            fs::create_dir_all(&ignored_dir).expect("ignored dir");
            fs::create_dir_all(&outside_dir).expect("outside dir");
            let records = vec![
                json!({
                    "reason": "compiler-artifact",
                    "linked_paths": [ignored_dir.display().to_string()],
                }),
                json!({
                    "reason": "build-script-executed",
                }),
                json!({
                    "reason": "build-script-executed",
                    "linked_paths": [
                        false,
                        "",
                        "native=",
                        missing_linked.display().to_string(),
                        format!("native={}", native_dir.display()),
                        bare_dir.display().to_string(),
                        bare_dir.display().to_string(),
                        outside_dir.display().to_string(),
                    ],
                }),
            ];
            assert_eq!(
                build_script_linked_paths(&records, &missing_target),
                Vec::<PathBuf>::new()
            );
            let found = build_script_linked_paths(&records, &target);
            assert_eq!(
                found,
                vec![
                    native_dir.canonicalize().expect("canonical native dir"),
                    bare_dir.canonicalize().expect("canonical bare dir"),
                ]
            );
        }
    }

    mod package_cargo_env {
        #![expect(
            clippy::expect_used,
            reason = "CARGO env var and temporary manifest fixtures must be available"
        )]
        use super::super::package_cargo_env;
        use serde_json::json;
        use std::env;
        use std::fs;
        use std::path::Path;

        #[test]
        fn matches_exact_package_among_same_name_entries_by_manifest_path() {
            let cargo_bin = env::var("CARGO").expect("CARGO must be set by cargo test");
            let manifest = Path::new("/repo/crates/demo/Cargo.toml");
            let pkg_dir = Path::new("/repo/crates/demo");
            let project = json!({
                "packages": [
                    {
                        "name": "demo",
                        "manifest_path": "/repo/crates/shadow/Cargo.toml",
                        "version": "9.9.9",
                        "authors": ["Wrong"],
                        "description": "wrong",
                        "homepage": "https://wrong.example",
                        "repository": "https://wrong.example/repo",
                        "license": "GPL-3.0",
                        "license_file": "WRONG_LICENSE",
                        "readme": "WRONG.md",
                        "rust_version": "1.70.0",
                    },
                    {
                        "name": "demo",
                        "manifest_path": "/repo/crates/demo/Cargo.toml",
                        "version": "1.2.3-rc.1",
                        "authors": ["Alice", "Bob"],
                        "description": "demo crate",
                        "homepage": "https://demo.example",
                        "repository": "https://demo.example/repo",
                        "license": "MIT",
                        "license_file": "LICENSE",
                        "readme": "README.md",
                        "rust_version": "1.100.1",
                    }
                ]
            });
            let vars = package_cargo_env(Some(&project), "demo", manifest, pkg_dir);
            let expected: Vec<(String, String)> = [
                ("CARGO", cargo_bin.as_str()),
                ("CARGO_MANIFEST_DIR", "/repo/crates/demo"),
                ("CARGO_MANIFEST_PATH", "/repo/crates/demo/Cargo.toml"),
                ("CARGO_PKG_NAME", "demo"),
                ("CARGO_PKG_VERSION", "1.2.3-rc.1"),
                ("CARGO_PKG_VERSION_MAJOR", "1"),
                ("CARGO_PKG_VERSION_MINOR", "2"),
                ("CARGO_PKG_VERSION_PATCH", "3"),
                ("CARGO_PKG_VERSION_PRE", "rc.1"),
                ("CARGO_PKG_AUTHORS", "Alice:Bob"),
                ("CARGO_PKG_DESCRIPTION", "demo crate"),
                ("CARGO_PKG_HOMEPAGE", "https://demo.example"),
                ("CARGO_PKG_REPOSITORY", "https://demo.example/repo"),
                ("CARGO_PKG_LICENSE", "MIT"),
                ("CARGO_PKG_LICENSE_FILE", "LICENSE"),
                ("CARGO_PKG_README", "README.md"),
                ("CARGO_PKG_RUST_VERSION", "1.100.1"),
            ]
            .into_iter()
            .map(|(key, val)| (key.to_owned(), val.to_owned()))
            .collect();
            assert_eq!(vars, expected);
        }

        #[test]
        fn falls_back_to_matching_package_name_when_manifest_path_differs() {
            let cargo_bin = env::var("CARGO").expect("CARGO must be set by cargo test");
            let manifest = Path::new("/alt/demo/Cargo.toml");
            let pkg_dir = Path::new("/alt/demo");
            let project = json!({
                "packages": [
                    {
                        "name": "other",
                        "manifest_path": "/repo/other/Cargo.toml",
                        "version": "9.0.0",
                        "license": "Apache-2.0",
                    },
                    {
                        "name": "demo",
                        "manifest_path": "/repo/demo/Cargo.toml",
                        "version": "2.4.6",
                        "license": "MIT",
                    }
                ]
            });
            let vars = package_cargo_env(Some(&project), "demo", manifest, pkg_dir);
            let expected: Vec<(String, String)> = [
                ("CARGO", cargo_bin.as_str()),
                ("CARGO_MANIFEST_DIR", "/alt/demo"),
                ("CARGO_MANIFEST_PATH", "/alt/demo/Cargo.toml"),
                ("CARGO_PKG_NAME", "demo"),
                ("CARGO_PKG_VERSION", "2.4.6"),
                ("CARGO_PKG_VERSION_MAJOR", "2"),
                ("CARGO_PKG_VERSION_MINOR", "4"),
                ("CARGO_PKG_VERSION_PATCH", "6"),
                ("CARGO_PKG_VERSION_PRE", ""),
                ("CARGO_PKG_DESCRIPTION", ""),
                ("CARGO_PKG_HOMEPAGE", ""),
                ("CARGO_PKG_REPOSITORY", ""),
                ("CARGO_PKG_LICENSE", "MIT"),
                ("CARGO_PKG_LICENSE_FILE", ""),
                ("CARGO_PKG_README", ""),
                ("CARGO_PKG_RUST_VERSION", ""),
            ]
            .into_iter()
            .map(|(key, val)| (key.to_owned(), val.to_owned()))
            .collect();
            assert_eq!(vars, expected);
        }

        #[test]
        fn falls_back_to_manifest_file_when_project_metadata_is_none() {
            let cargo_bin = env::var("CARGO").expect("CARGO must be set by cargo test");
            let dir = tempfile::tempdir().expect("tempdir");
            let manifest = dir.path().join("Cargo.toml");
            fs::write(
                &manifest,
                concat!(
                    "[package]\n",
                    "name = \"demo\"\n",
                    "version = \"3.5.7\"\n",
                    "authors = [\"Ada\"]\n",
                    "license = \"MIT\"\n",
                ),
            )
            .expect("write Cargo.toml");
            let vars = package_cargo_env(None, "demo", &manifest, dir.path());
            let expected: Vec<(String, String)> = [
                ("CARGO", cargo_bin.as_str()),
                ("CARGO_MANIFEST_DIR", &dir.path().to_string_lossy()),
                ("CARGO_MANIFEST_PATH", &manifest.to_string_lossy()),
                ("CARGO_PKG_NAME", "demo"),
                ("CARGO_PKG_VERSION", "3.5.7"),
                ("CARGO_PKG_VERSION_MAJOR", "3"),
                ("CARGO_PKG_VERSION_MINOR", "5"),
                ("CARGO_PKG_VERSION_PATCH", "7"),
                ("CARGO_PKG_VERSION_PRE", ""),
                ("CARGO_PKG_AUTHORS", "Ada"),
                ("CARGO_PKG_DESCRIPTION", ""),
                ("CARGO_PKG_HOMEPAGE", ""),
                ("CARGO_PKG_REPOSITORY", ""),
                ("CARGO_PKG_LICENSE", "MIT"),
                ("CARGO_PKG_LICENSE_FILE", ""),
                ("CARGO_PKG_README", ""),
                ("CARGO_PKG_RUST_VERSION", ""),
            ]
            .into_iter()
            .map(|(key, val)| (key.to_owned(), val.to_owned()))
            .collect();
            assert_eq!(vars, expected);
        }

        #[test]
        fn falls_back_to_manifest_file_when_metadata_has_no_matching_package() {
            let cargo_bin = env::var("CARGO").expect("CARGO must be set by cargo test");
            let dir = tempfile::tempdir().expect("tempdir");
            let manifest = dir.path().join("Cargo.toml");
            fs::write(
                &manifest,
                "[package]\nname = \"demo\"\nversion = \"4.1.0\"\nlicense = \"Apache-2.0\"\n",
            )
            .expect("write Cargo.toml");
            let project = json!({
                "packages": [{
                    "name": "unrelated",
                    "manifest_path": "/repo/unrelated/Cargo.toml",
                    "version": "9.9.9",
                    "license": "WRONG",
                }]
            });
            let vars = package_cargo_env(Some(&project), "demo", &manifest, dir.path());
            let expected: Vec<(String, String)> = [
                ("CARGO", cargo_bin.as_str()),
                ("CARGO_MANIFEST_DIR", &dir.path().to_string_lossy()),
                ("CARGO_MANIFEST_PATH", &manifest.to_string_lossy()),
                ("CARGO_PKG_NAME", "demo"),
                ("CARGO_PKG_VERSION", "4.1.0"),
                ("CARGO_PKG_VERSION_MAJOR", "4"),
                ("CARGO_PKG_VERSION_MINOR", "1"),
                ("CARGO_PKG_VERSION_PATCH", "0"),
                ("CARGO_PKG_VERSION_PRE", ""),
                ("CARGO_PKG_DESCRIPTION", ""),
                ("CARGO_PKG_HOMEPAGE", ""),
                ("CARGO_PKG_REPOSITORY", ""),
                ("CARGO_PKG_LICENSE", "Apache-2.0"),
                ("CARGO_PKG_LICENSE_FILE", ""),
                ("CARGO_PKG_README", ""),
                ("CARGO_PKG_RUST_VERSION", ""),
            ]
            .into_iter()
            .map(|(key, val)| (key.to_owned(), val.to_owned()))
            .collect();
            assert_eq!(vars, expected);
        }

        #[test]
        fn omits_version_vars_when_matched_package_has_no_version() {
            let cargo_bin = env::var("CARGO").expect("CARGO must be set by cargo test");
            let manifest = Path::new("/repo/noversion/Cargo.toml");
            let pkg_dir = Path::new("/repo/noversion");
            let project = json!({
                "packages": [{
                    "name": "noversion",
                    "manifest_path": "/repo/noversion/Cargo.toml",
                    "license": "MIT",
                }]
            });
            let vars = package_cargo_env(Some(&project), "noversion", manifest, pkg_dir);
            let expected: Vec<(String, String)> = [
                ("CARGO", cargo_bin.as_str()),
                ("CARGO_MANIFEST_DIR", "/repo/noversion"),
                ("CARGO_MANIFEST_PATH", "/repo/noversion/Cargo.toml"),
                ("CARGO_PKG_NAME", "noversion"),
                ("CARGO_PKG_DESCRIPTION", ""),
                ("CARGO_PKG_HOMEPAGE", ""),
                ("CARGO_PKG_REPOSITORY", ""),
                ("CARGO_PKG_LICENSE", "MIT"),
                ("CARGO_PKG_LICENSE_FILE", ""),
                ("CARGO_PKG_README", ""),
                ("CARGO_PKG_RUST_VERSION", ""),
            ]
            .into_iter()
            .map(|(key, val)| (key.to_owned(), val.to_owned()))
            .collect();
            assert_eq!(vars, expected);
        }

        #[test]
        fn defaults_cargo_env_to_cargo_when_unset() {
            use std::process::Command;

            const PROBE: &str = "coverage::test_support::assert_unset_cargo_defaults_to_cargo";

            let out = Command::new(env::current_exe().expect("test binary"))
                .args(["--exact", PROBE, "--ignored"])
                .env_remove("CARGO")
                .env("RTI_TEST_PKG_NAME", "noversion")
                .output()
                .expect("run unset CARGO probe");
            assert!(
                out.status.success(),
                "unset CARGO probe failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        }
    }
}

#[cfg(test)]
mod proptests {
    //! Property tests for isolated coverage calculation and execution.
    #![expect(
        clippy::unseparated_literal_suffix,
        reason = "proptest strategies use compact numeric range bounds"
    )]

    mod combined_coverage {
        #![expect(
            clippy::disallowed_methods,
            clippy::expect_used,
            reason = "synthetic totals stay bounded above missed counts and JSON serialization is infallible"
        )]
        use super::super::{AxisCoverage, CombinedCoverage, FunctionHit, Metrics};
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use serde_json::json;

        mod is_covered {
            use super::{
                AxisCoverage, CombinedCoverage, Config, FunctionHit, Metrics, any, proptest,
            };

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn matches_metrics_completeness_and_rejects_missing(
                    hit in any::<bool>(),
                    lm in 0usize..5,
                    lextra in 0usize..5,
                    rm in 0usize..5,
                    rextra in 0usize..5,
                    bm in 0usize..5,
                    bextra in 0usize..5,
                ) {
                    let metrics = Metrics {
                        branches: AxisCoverage::try_new(bm, bm.saturating_add(bextra))
                            .expect("valid"),
                        function: if hit {
                            FunctionHit::Hit
                        } else {
                            FunctionHit::Missed
                        },
                        lines: AxisCoverage::try_new(lm, lm.saturating_add(lextra)).expect("valid"),
                        regions: AxisCoverage::try_new(rm, rm.saturating_add(rextra))
                            .expect("valid"),
                    };
                    let complete = Metrics {
                        branches: AxisCoverage::try_new(0, bextra).expect("valid"),
                        function: FunctionHit::Hit,
                        lines: AxisCoverage::try_new(0, lextra).expect("valid"),
                        regions: AxisCoverage::try_new(0, rextra).expect("valid"),
                    };
                    assert!(CombinedCoverage::Measured(complete).is_covered());
                    assert_eq!(
                        CombinedCoverage::Measured(metrics).is_covered(),
                        metrics.is_complete()
                    );
                    assert!(!CombinedCoverage::NoMatchingTests.is_covered());
                }
            }
        }

        mod serialize {
            use super::{
                AxisCoverage, CombinedCoverage, Config, FunctionHit, Metrics, any, json, proptest,
            };

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn emits_exact_wire_schema_for_measured_and_missing(
                    hit in any::<bool>(),
                    lm in 0usize..5,
                    lextra in 1usize..5,
                    rm in 0usize..5,
                    rextra in 1usize..5,
                    bm in 0usize..5,
                    bextra in 1usize..5,
                ) {
                    let complete = Metrics {
                        branches: AxisCoverage::try_new(0, bextra).expect("valid"),
                        function: FunctionHit::Hit,
                        lines: AxisCoverage::try_new(0, lextra).expect("valid"),
                        regions: AxisCoverage::try_new(0, rextra).expect("valid"),
                    };
                    assert_eq!(
                        serde_json::to_value(CombinedCoverage::Measured(complete))
                            .expect("serialize complete"),
                        json!({
                            "covered": true,
                            "metrics": complete,
                        })
                    );
                    for single_miss in [
                        Metrics {
                            function: FunctionHit::Missed,
                            ..complete
                        },
                        Metrics {
                            lines: AxisCoverage::try_new(1, lextra).expect("1 <= lextra"),
                            ..complete
                        },
                        Metrics {
                            regions: AxisCoverage::try_new(1, rextra).expect("1 <= rextra"),
                            ..complete
                        },
                        Metrics {
                            branches: AxisCoverage::try_new(1, bextra).expect("1 <= bextra"),
                            ..complete
                        },
                    ] {
                        assert_eq!(
                            serde_json::to_value(CombinedCoverage::Measured(single_miss))
                                .expect("serialize single-axis miss"),
                            json!({
                                "covered": false,
                                "metrics": single_miss,
                            })
                        );
                    }
                    let metrics = Metrics {
                        branches: AxisCoverage::try_new(bm, bm.saturating_add(bextra))
                            .expect("valid"),
                        function: if hit {
                            FunctionHit::Hit
                        } else {
                            FunctionHit::Missed
                        },
                        lines: AxisCoverage::try_new(lm, lm.saturating_add(lextra))
                            .expect("valid"),
                        regions: AxisCoverage::try_new(rm, rm.saturating_add(rextra))
                            .expect("valid"),
                    };
                    assert_eq!(
                        serde_json::to_value(CombinedCoverage::Measured(metrics))
                            .expect("serialize measured"),
                        json!({
                            "covered": metrics.is_complete(),
                            "metrics": metrics,
                        })
                    );
                    assert_eq!(
                        serde_json::to_value(CombinedCoverage::NoMatchingTests)
                            .expect("serialize missing"),
                        json!({
                            "covered": false,
                            "reason": "no matching unit or property tests found",
                        })
                    );
                }
            }
        }
    }

    mod suite_coverage {
        #![expect(
            clippy::disallowed_methods,
            clippy::expect_used,
            reason = "synthetic totals stay bounded above missed counts and JSON serialization is infallible"
        )]
        use super::super::{AxisCoverage, FunctionHit, Metrics, SuiteCoverage};
        use crate::selection::TestName;
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use serde_json::json;

        mod is_covered {
            use super::{
                AxisCoverage, Config, FunctionHit, Metrics, SuiteCoverage, TestName, any, proptest,
            };

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn matches_metrics_completeness_and_rejects_missing(
                    hit in any::<bool>(),
                    lm in 0usize..5,
                    lextra in 0usize..5,
                    rm in 0usize..5,
                    rextra in 0usize..5,
                    bm in 0usize..5,
                    bextra in 0usize..5,
                    case_name in "[a-z]{1,6}",
                ) {
                    let metrics = Metrics {
                        branches: AxisCoverage::try_new(bm, bm.saturating_add(bextra))
                            .expect("valid"),
                        function: if hit {
                            FunctionHit::Hit
                        } else {
                            FunctionHit::Missed
                        },
                        lines: AxisCoverage::try_new(lm, lm.saturating_add(lextra)).expect("valid"),
                        regions: AxisCoverage::try_new(rm, rm.saturating_add(rextra))
                            .expect("valid"),
                    };
                    let test =
                        TestName::try_new(format!("tests::fn_a::{case_name}")).expect("valid test");
                    let complete = Metrics {
                        branches: AxisCoverage::try_new(0, bextra).expect("valid"),
                        function: FunctionHit::Hit,
                        lines: AxisCoverage::try_new(0, lextra).expect("valid"),
                        regions: AxisCoverage::try_new(0, rextra).expect("valid"),
                    };
                    assert!(
                        SuiteCoverage::Measured {
                            metrics: complete,
                            tests_run: vec![test.clone()],
                        }
                        .is_covered()
                    );
                    assert_eq!(
                        SuiteCoverage::Measured {
                            metrics,
                            tests_run: vec![test],
                        }
                        .is_covered(),
                        metrics.is_complete()
                    );
                    assert!(!SuiteCoverage::NoMatchingTests.is_covered());
                }
            }
        }

        mod serialize {
            use super::{
                AxisCoverage, Config, FunctionHit, Metrics, SuiteCoverage, TestName, any, json,
                proptest,
            };

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn emits_exact_wire_schema_for_measured_and_missing(
                    hit in any::<bool>(),
                    lm in 0usize..5,
                    lextra in 1usize..5,
                    rm in 0usize..5,
                    rextra in 1usize..5,
                    bm in 0usize..5,
                    bextra in 1usize..5,
                    case_name in "[a-z]{1,6}",
                ) {
                    let name = format!("tests::fn_a::{case_name}");
                    let test = TestName::try_new(name.clone()).expect("valid test");
                    let complete = Metrics {
                        branches: AxisCoverage::try_new(0, bextra).expect("valid"),
                        function: FunctionHit::Hit,
                        lines: AxisCoverage::try_new(0, lextra).expect("valid"),
                        regions: AxisCoverage::try_new(0, rextra).expect("valid"),
                    };
                    assert_eq!(
                        serde_json::to_value(SuiteCoverage::Measured {
                            metrics: complete,
                            tests_run: vec![test.clone()],
                        })
                        .expect("serialize complete"),
                        json!({
                            "covered": true,
                            "tests_run": [&name],
                            "metrics": complete,
                        })
                    );
                    for single_miss in [
                        Metrics {
                            function: FunctionHit::Missed,
                            ..complete
                        },
                        Metrics {
                            lines: AxisCoverage::try_new(1, lextra).expect("1 <= lextra"),
                            ..complete
                        },
                        Metrics {
                            regions: AxisCoverage::try_new(1, rextra).expect("1 <= rextra"),
                            ..complete
                        },
                        Metrics {
                            branches: AxisCoverage::try_new(1, bextra).expect("1 <= bextra"),
                            ..complete
                        },
                    ] {
                        assert_eq!(
                            serde_json::to_value(SuiteCoverage::Measured {
                                metrics: single_miss,
                                tests_run: vec![test.clone()],
                            })
                            .expect("serialize single-axis miss"),
                            json!({
                                "covered": false,
                                "tests_run": [&name],
                                "metrics": single_miss,
                            })
                        );
                    }
                    let metrics = Metrics {
                        branches: AxisCoverage::try_new(bm, bm.saturating_add(bextra))
                            .expect("valid"),
                        function: if hit {
                            FunctionHit::Hit
                        } else {
                            FunctionHit::Missed
                        },
                        lines: AxisCoverage::try_new(lm, lm.saturating_add(lextra))
                            .expect("valid"),
                        regions: AxisCoverage::try_new(rm, rm.saturating_add(rextra))
                            .expect("valid"),
                    };
                    assert_eq!(
                        serde_json::to_value(SuiteCoverage::Measured {
                            metrics,
                            tests_run: vec![test],
                        })
                        .expect("serialize measured"),
                        json!({
                            "covered": metrics.is_complete(),
                            "tests_run": [name],
                            "metrics": metrics,
                        })
                    );
                    assert_eq!(
                        serde_json::to_value(SuiteCoverage::NoMatchingTests)
                            .expect("serialize missing"),
                        json!({
                            "covered": false,
                            "tests_run": [],
                            "reason": "no matching tests found",
                        })
                    );
                }
            }
        }
    }

    mod coverage_row {
        #![expect(
            clippy::disallowed_methods,
            clippy::expect_used,
            reason = "synthetic line spans and identities are valid and JSON serialization is infallible"
        )]
        use super::super::{
            AxisCoverage, CombinedCoverage, CoverageDetail, CoverageRow, FunctionHit, LineSpan,
            Metrics, SuiteCoverage,
        };
        use crate::selection::{FunctionIdentity, TestName};
        use crate::workspace::{PackageName, SourcePath, TargetName};
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use serde_json::json;

        fn suite_for(covered: bool) -> SuiteCoverage {
            if covered {
                SuiteCoverage::Measured {
                    metrics: Metrics {
                        branches: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                        function: FunctionHit::Hit,
                        lines: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                        regions: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                    },
                    tests_run: vec![
                        TestName::try_new("tests::demo::case".to_owned()).expect("valid test"),
                    ],
                }
            } else {
                SuiteCoverage::NoMatchingTests
            }
        }

        fn combined_for(covered: bool) -> CombinedCoverage {
            if covered {
                CombinedCoverage::Measured(Metrics {
                    branches: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                    function: FunctionHit::Hit,
                    lines: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                    regions: AxisCoverage::try_new(0, 1).expect("0 <= 1"),
                })
            } else {
                CombinedCoverage::NoMatchingTests
            }
        }

        fn row_with(start: usize, extra: usize, detail: CoverageDetail) -> CoverageRow {
            CoverageRow {
                detail,
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                function: FunctionIdentity::try_new("pkg::demo".to_owned()).expect("valid fn"),
                package: PackageName::try_new("pkg".to_owned()).expect("valid pkg"),
                span_lines: LineSpan::try_new(start, start.saturating_add(extra)).expect("valid"),
                target: TargetName::try_new("pkg".to_owned()).expect("valid target"),
            }
        }

        mod passed {
            use super::super::super::{PrivateClientCoverage, PrivateClients};
            use super::{Config, CoverageDetail, any, combined_for, proptest, row_with, suite_for};
            use crate::selection::ClientPrefixes;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn matches_public_conjunction_and_private_nonempty_clients(
                    unit_ok in any::<bool>(),
                    prop_ok in any::<bool>(),
                    comb_ok in any::<bool>(),
                    has_covering in any::<bool>(),
                    has_combined in any::<bool>(),
                ) {
                    let public_row = row_with(
                        1,
                        2,
                        CoverageDetail::Public {
                            combined: combined_for(comb_ok),
                            property: suite_for(prop_ok),
                            unit: suite_for(unit_ok),
                        },
                    );
                    assert_eq!(public_row.passed(), unit_ok && prop_ok);

                    let client_prefixes =
                        ClientPrefixes::from_contract::<&str, _>(&[], &["c"]).expect("prefixes");
                    let mut clients = PrivateClients::new();
                    clients
                        .try_insert(
                            client_prefixes,
                            PrivateClientCoverage {
                                combined_covered: has_covering || has_combined,
                                property_covered: has_covering,
                                unit_covered: has_covering,
                            },
                        )
                        .expect("unique");
                    let private_row = row_with(1, 2, CoverageDetail::Private { clients });
                    assert_eq!(private_row.passed(), has_covering);
                }
            }
        }

        mod combined_passed {
            use super::super::super::{PrivateClientCoverage, PrivateClients};
            use super::{Config, CoverageDetail, any, combined_for, proptest, row_with, suite_for};
            use crate::selection::ClientPrefixes;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn matches_combined_coverage_across_visibilities(
                    unit_ok in any::<bool>(),
                    prop_ok in any::<bool>(),
                    comb_ok in any::<bool>(),
                    has_covering in any::<bool>(),
                    has_combined in any::<bool>(),
                ) {
                    let public_row = row_with(
                        1,
                        2,
                        CoverageDetail::Public {
                            combined: combined_for(comb_ok),
                            property: suite_for(prop_ok),
                            unit: suite_for(unit_ok),
                        },
                    );
                    assert_eq!(public_row.combined_passed(), comb_ok);

                    let client_prefixes =
                        ClientPrefixes::from_contract::<&str, _>(&[], &["c"]).expect("prefixes");
                    let combined_present = has_covering || has_combined;
                    let mut clients = PrivateClients::new();
                    clients
                        .try_insert(
                            client_prefixes,
                            PrivateClientCoverage {
                                combined_covered: combined_present,
                                property_covered: has_covering,
                                unit_covered: has_covering,
                            },
                        )
                        .expect("unique");
                    let private_row = row_with(1, 2, CoverageDetail::Private { clients });
                    assert_eq!(private_row.combined_passed(), combined_present);
                }
            }
        }

        mod serialize {
            use super::super::super::{PrivateClientCoverage, PrivateClients};
            use super::{
                Config, CoverageDetail, any, combined_for, json, proptest, row_with, suite_for,
            };
            use crate::selection::ClientPrefixes;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn emits_consistent_derived_flags_for_public_and_private(
                    start in 1usize..50,
                    extra in 0usize..20,
                    unit_ok in any::<bool>(),
                    prop_ok in any::<bool>(),
                    comb_ok in any::<bool>(),
                    has_covering in any::<bool>(),
                    has_combined in any::<bool>(),
                    client in "[a-z]{1,6}",
                ) {
                    let end = start.saturating_add(extra);
                    let unit = suite_for(unit_ok);
                    let property = suite_for(prop_ok);
                    let combined = combined_for(comb_ok);
                    let public_row = row_with(
                        start,
                        extra,
                        CoverageDetail::Public {
                            combined,
                            property: property.clone(),
                            unit: unit.clone(),
                        },
                    );
                    assert_eq!(
                        serde_json::to_value(&public_row).expect("serialize public"),
                        json!({
                            "file": "src/lib.rs",
                            "function": "pkg::demo",
                            "visibility": "public",
                            "package": "pkg",
                            "target": "pkg",
                            "span_lines": [start, end],
                            "passed": unit_ok && prop_ok,
                            "combined_passed": comb_ok,
                            "unit": unit,
                            "property": property,
                            "combined": combined,
                        })
                    );

                    let unit_only_name = format!("{client}_u");
                    let prop_only_name = format!("{client}_p");
                    let both_name = format!("{client}_both");
                    let comb_name = format!("{client}_comb");
                    let unit_only_prefixes =
                        ClientPrefixes::from_contract::<&str, _>(&[], &[unit_only_name.as_str()])
                            .expect("unit-only prefixes");
                    let prop_only_prefixes =
                        ClientPrefixes::from_contract::<&str, _>(&[], &[prop_only_name.as_str()])
                            .expect("prop-only prefixes");
                    let both_prefixes =
                        ClientPrefixes::from_contract::<&str, _>(&[], &[both_name.as_str()])
                            .expect("both prefixes");
                    let comb_prefixes =
                        ClientPrefixes::from_contract::<&str, _>(&[], &[comb_name.as_str()])
                            .expect("comb prefixes");

                    let mut clients = PrivateClients::new();
                    clients
                        .try_insert(
                            unit_only_prefixes.clone(),
                            PrivateClientCoverage {
                                combined_covered: false,
                                property_covered: false,
                                unit_covered: true,
                            },
                        )
                        .expect("unique");
                    clients
                        .try_insert(
                            prop_only_prefixes.clone(),
                            PrivateClientCoverage {
                                combined_covered: false,
                                property_covered: true,
                                unit_covered: false,
                            },
                        )
                        .expect("unique");
                    if has_combined {
                        clients
                            .try_insert(
                                comb_prefixes.clone(),
                                PrivateClientCoverage {
                                    combined_covered: true,
                                    property_covered: false,
                                    unit_covered: false,
                                },
                            )
                            .expect("unique");
                    }
                    if has_covering {
                        clients
                            .try_insert(
                                both_prefixes.clone(),
                                PrivateClientCoverage {
                                    combined_covered: true,
                                    property_covered: true,
                                    unit_covered: true,
                                },
                            )
                            .expect("unique");
                    }
                    let covering_clients: Vec<_> = has_covering
                        .then(|| both_prefixes.unit().clone())
                        .into_iter()
                        .collect();
                    let unit_clients = if has_covering {
                        vec![
                            both_prefixes.unit().clone(),
                            unit_only_prefixes.unit().clone(),
                        ]
                    } else {
                        vec![unit_only_prefixes.unit().clone()]
                    };
                    let property_clients = if has_covering {
                        vec![
                            both_prefixes.property().clone(),
                            prop_only_prefixes.property().clone(),
                        ]
                    } else {
                        vec![prop_only_prefixes.property().clone()]
                    };
                    let combined_present = has_covering || has_combined;
                    let combined_clients: Vec<_> = if has_covering && has_combined {
                        vec![both_prefixes.unit().clone(), comb_prefixes.unit().clone()]
                    } else if has_covering {
                        vec![both_prefixes.unit().clone()]
                    } else if has_combined {
                        vec![comb_prefixes.unit().clone()]
                    } else {
                        Vec::new()
                    };
                    let private_row = row_with(
                        start,
                        extra,
                        CoverageDetail::Private { clients },
                    );
                    assert_eq!(
                        serde_json::to_value(&private_row).expect("serialize private"),
                        json!({
                            "file": "src/lib.rs",
                            "function": "pkg::demo",
                            "visibility": "private",
                            "package": "pkg",
                            "target": "pkg",
                            "span_lines": [start, end],
                            "passed": has_covering,
                            "combined_passed": combined_present,
                            "covering_clients": covering_clients,
                            "unit_clients": unit_clients,
                            "property_clients": property_clients,
                            "combined_clients": combined_clients,
                        })
                    );

                    // Deterministic lexicographical ordering across nested and root client prefixes.
                    let nested = ClientPrefixes::from_contract(&[client.as_str()], &["sub"])
                        .expect("nested prefixes");
                    let root = ClientPrefixes::from_contract::<&str, _>(&[], &[client.as_str()])
                        .expect("root prefixes");
                    let mut nested_clients = PrivateClients::new();
                    nested_clients
                        .try_insert(
                            root.clone(),
                            PrivateClientCoverage {
                                combined_covered: true,
                                property_covered: true,
                                unit_covered: true,
                            },
                        )
                        .expect("unique root");
                    nested_clients
                        .try_insert(
                            nested.clone(),
                            PrivateClientCoverage {
                                combined_covered: true,
                                property_covered: true,
                                unit_covered: true,
                            },
                        )
                        .expect("unique nested");
                    let mut expected_unit = vec![nested.unit().clone(), root.unit().clone()];
                    expected_unit.sort();
                    let mut expected_prop =
                        vec![nested.property().clone(), root.property().clone()];
                    expected_prop.sort();
                    let witness = row_with(
                        start,
                        extra,
                        CoverageDetail::Private {
                            clients: nested_clients,
                        },
                    );
                    assert_eq!(
                        serde_json::to_value(&witness).expect("serialize private witness"),
                        json!({
                            "file": "src/lib.rs",
                            "function": "pkg::demo",
                            "visibility": "private",
                            "package": "pkg",
                            "target": "pkg",
                            "span_lines": [start, end],
                            "passed": true,
                            "combined_passed": true,
                            "covering_clients": expected_unit,
                            "unit_clients": expected_unit,
                            "property_clients": expected_prop,
                            "combined_clients": expected_unit,
                        })
                    );
                }
            }
        }
    }

    mod private_clients {
        #![expect(clippy::expect_used, reason = "generated prefixes are valid")]

        mod new {
            use super::super::super::PrivateClients;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(16))]
                #[test]
                fn always_starts_with_zero_covering_clients(_seed in any::<u8>()) {
                    prop_assert_eq!(PrivateClients::new().covering_count(), 0);
                }
            }
        }

        mod try_insert {
            use super::super::super::{PrivateClientCoverage, PrivateClients, PrivateClientsError};
            use crate::selection::ClientPrefixes;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn rejects_generated_colliding_unit_or_property_prefixes(
                    leaf in "[a-z]{1,6}",
                    unit_covered in any::<bool>(),
                    property_covered in any::<bool>(),
                    combined_covered in any::<bool>(),
                ) {
                    let entry = PrivateClientCoverage {
                        combined_covered,
                        property_covered,
                        unit_covered,
                    };
                    let root_u =
                        ClientPrefixes::from_contract::<&str, _>(&[], &["tests", leaf.as_str()])
                            .expect("root unit");
                    let mod_u = ClientPrefixes::from_contract(&["tests"], &[leaf.as_str()])
                        .expect("mod unit");
                    let mut u_set = PrivateClients::new();
                    prop_assert_eq!(u_set.try_insert(root_u, entry), Ok(()));
                    prop_assert_eq!(
                        u_set.try_insert(mod_u.clone(), entry),
                        Err(PrivateClientsError::DuplicateUnitPrefix {
                            prefix: mod_u.unit().clone(),
                        })
                    );

                    let root_p = ClientPrefixes::from_contract::<&str, _>(
                        &[],
                        &["proptests", leaf.as_str()],
                    )
                    .expect("root prop");
                    let mod_p = ClientPrefixes::from_contract(&["proptests"], &[leaf.as_str()])
                        .expect("mod prop");
                    let mut p_set = PrivateClients::new();
                    prop_assert_eq!(p_set.try_insert(root_p, entry), Ok(()));
                    prop_assert_eq!(
                        p_set.try_insert(mod_p.clone(), entry),
                        Err(PrivateClientsError::DuplicatePropertyPrefix {
                            prefix: mod_p.property().clone(),
                        })
                    );
                }
            }
        }

        mod covering_count {
            use super::super::super::{PrivateClientCoverage, PrivateClients};
            use crate::selection::ClientPrefixes;
            use proptest::collection::vec;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn matches_number_of_clients_covering_both_suites(
                    flags in vec((any::<bool>(), any::<bool>(), any::<bool>()), 0..6),
                ) {
                    let mut set = PrivateClients::new();
                    let mut expected: usize = 0;
                    for (idx, (unit_covered, property_covered, combined_covered)) in
                        flags.into_iter().enumerate()
                    {
                        let name = format!("c{idx}");
                        let pfx = ClientPrefixes::from_contract::<&str, _>(&[], &[name.as_str()])
                            .expect("pfx");
                        set.try_insert(
                            pfx,
                            PrivateClientCoverage {
                                combined_covered,
                                property_covered,
                                unit_covered,
                            },
                        )
                        .expect("unique");
                        if unit_covered && property_covered {
                            expected = expected.checked_add(1).expect("bounded count");
                        }
                    }
                    prop_assert_eq!(set.covering_count(), expected);
                }
            }
        }
    }

    mod private_client_coverage {
        mod covers_both {
            use super::super::super::PrivateClientCoverage;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn matches_unit_and_property_conjunction(
                    unit_covered in any::<bool>(),
                    property_covered in any::<bool>(),
                    combined_covered in any::<bool>(),
                ) {
                    let entry = PrivateClientCoverage {
                        combined_covered,
                        property_covered,
                        unit_covered,
                    };
                    prop_assert_eq!(entry.covers_both(), unit_covered && property_covered);
                }
            }
        }
    }

    mod tests_report {
        #![expect(
            clippy::expect_used,
            reason = "generated package/test names are valid and JSON serialization is infallible"
        )]
        use super::super::{TestBatchFailure, TestsReport};
        use crate::selection::TestName;
        use crate::workspace::PackageName;
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use serde_json::json;

        fn sample_failure(
            pkg: &str,
            target: &str,
            tests: usize,
            timed_out: bool,
        ) -> TestBatchFailure {
            TestBatchFailure {
                incomplete_tests: timed_out.then(|| {
                    vec![TestName::try_new("tests::f::hung".to_owned()).expect("valid test")]
                }),
                output: "boom".to_owned(),
                package: PackageName::try_new(pkg.to_owned()).expect("valid pkg"),
                target: target.to_owned(),
                tests,
            }
        }

        mod passed {
            use super::{Config, TestsReport, any, proptest, sample_failure};

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn matches_empty_missing_and_failures(
                    unit_tests in 0usize..20,
                    property_tests in 0usize..20,
                    has_missing in any::<bool>(),
                    has_failure in any::<bool>(),
                ) {
                    let report = TestsReport {
                        failures: has_failure
                            .then(|| sample_failure("pkg", "pkg", 1, false))
                            .into_iter()
                            .collect(),
                        missing: has_missing
                            .then(|| "missing unit tests for f".to_owned())
                            .into_iter()
                            .collect(),
                        property_tests,
                        unit_tests,
                    };
                    assert_eq!(report.passed(), !has_missing && !has_failure);
                }
            }
        }

        mod serialize {
            use super::{Config, TestsReport, any, json, proptest, sample_failure};

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn emits_consistent_passed_flag_and_optional_incomplete_tests(
                    unit_tests in 0usize..20,
                    property_tests in 0usize..20,
                    batch_len in 1usize..10,
                    has_missing in any::<bool>(),
                    has_failure in any::<bool>(),
                    timed_out in any::<bool>(),
                ) {
                    let missing: Vec<String> = has_missing
                        .then(|| "missing unit tests for f".to_owned())
                        .into_iter()
                        .collect();
                    let failures: Vec<_> = has_failure
                        .then(|| sample_failure("pkg", "unit", batch_len, timed_out))
                        .into_iter()
                        .collect();
                    let report = TestsReport {
                        failures,
                        missing: missing.clone(),
                        property_tests,
                        unit_tests,
                    };
                    let expected_failures = if has_failure {
                        if timed_out {
                            json!([{
                                "package": "pkg",
                                "target": "unit",
                                "tests": batch_len,
                                "incomplete_tests": ["tests::f::hung"],
                                "output": "boom",
                            }])
                        } else {
                            json!([{
                                "package": "pkg",
                                "target": "unit",
                                "tests": batch_len,
                                "output": "boom",
                            }])
                        }
                    } else {
                        json!([])
                    };
                    assert_eq!(
                        serde_json::to_value(&report).expect("serialize tests report"),
                        json!({
                            "passed": !has_missing && !has_failure,
                            "unit_tests": unit_tests,
                            "property_tests": property_tests,
                            "missing": missing,
                            "failures": expected_failures,
                        })
                    );
                }
            }
        }
    }

    mod metrics {
        //! Property tests for `AxisCoverage` and `Metrics`.
        #![expect(
            clippy::expect_used,
            reason = "proptest strategies generate total = missed + extra so missed <= total"
        )]
        use super::super::{AxisCoverage, FunctionHit, Metrics};
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        mod is_complete {
            #![expect(
                clippy::disallowed_methods,
                reason = "synthetic totals stay bounded above missed counts"
            )]
            use super::{AxisCoverage, Config, FunctionHit, Metrics, any, proptest};

            proptest! {
                #![proptest_config(Config::with_cases(64))]
                #[test]
                fn matches_zero_miss_conjunction(
                    hit in any::<bool>(),
                    lm in 0usize..3,
                    rm in 0usize..3,
                    bm in 0usize..3,
                ) {
                    let function = if hit { FunctionHit::Hit } else { FunctionHit::Missed };
                    let metrics = Metrics {
                        branches: AxisCoverage::try_new(bm, bm.saturating_add(2)).expect("valid"),
                        function,
                        lines: AxisCoverage::try_new(lm, lm.saturating_add(2)).expect("valid"),
                        regions: AxisCoverage::try_new(rm, rm.saturating_add(2)).expect("valid"),
                    };
                    assert_eq!(metrics.is_complete(), hit && lm == 0 && rm == 0 && bm == 0);
                }

                #[test]
                fn axis_coverage_enforces_missed_le_total(missed in 0usize..32, total in 0usize..32) {
                    let built = AxisCoverage::try_new(missed, total);
                    assert_eq!(built.is_ok(), missed <= total);
                }
            }
        }

        mod serialize {
            #![expect(
                clippy::disallowed_methods,
                reason = "synthetic totals stay bounded above missed counts"
            )]
            #![expect(
                clippy::indexing_slicing,
                reason = "JSON object keys are verified against emitted schema"
            )]
            use super::{AxisCoverage, Config, FunctionHit, Metrics, any, proptest};

            proptest! {
                #![proptest_config(Config::with_cases(64))]
                #[test]
                fn preserves_all_counts(
                    hit in any::<bool>(),
                    lm in 0usize..10,
                    lextra in 0usize..10,
                    rm in 0usize..10,
                    rextra in 0usize..10,
                    bm in 0usize..10,
                    bextra in 0usize..10,
                ) {
                    let lt = lm.saturating_add(lextra);
                    let rt = rm.saturating_add(rextra);
                    let bt = bm.saturating_add(bextra);
                    let function = if hit { FunctionHit::Hit } else { FunctionHit::Missed };
                    let metrics = Metrics {
                        branches: AxisCoverage::try_new(bm, bt).expect("valid"),
                        function,
                        lines: AxisCoverage::try_new(lm, lt).expect("valid"),
                        regions: AxisCoverage::try_new(rm, rt).expect("valid"),
                    };
                    let value = serde_json::to_value(metrics).expect("serialize metrics");
                    assert_eq!(value["functions"]["total"], 1usize);
                    assert_eq!(value["functions"]["missed"], usize::from(!hit));
                    assert_eq!(value["lines"]["total"], lt);
                    assert_eq!(value["lines"]["missed"], lm);
                    assert_eq!(value["regions"]["total"], rt);
                    assert_eq!(value["regions"]["missed"], rm);
                    assert_eq!(value["branches"]["total"], bt);
                    assert_eq!(value["branches"]["missed"], bm);
                }
            }
        }
    }

    mod allowed_external_prefixes {
        #![expect(
            clippy::expect_used,
            reason = "generated collision scenarios verify exact prefix outcomes"
        )]
        use super::super::{CoverageError, allowed_external_prefixes};
        use crate::SuiteClass;
        use crate::selection::{
            ExternalShorthand, InventoryCompleteness, TargetExternalCollisions, TestPrefix,
        };
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        proptest! {
            #![proptest_config(Config::with_cases(32))]
            #[test]
            fn complete_inventory_admits_uncolliding_shorthand(
                module in "mod_[a-z]{1,5}",
                owner in "fn_[a-z]{1,5}",
                suite in any::<SuiteClass>(),
            ) {
                let suite_mod = match suite {
                    SuiteClass::Unit => "tests",
                    SuiteClass::Property => "proptests",
                };
                let canonical =
                    TestPrefix::from_segments(&[module.as_str(), suite_mod, owner.as_str()])
                        .expect("valid canonical");
                let shorthand =
                    ExternalShorthand::from_segments(&[module.as_str(), owner.as_str()])
                        .expect("valid shorthand");
                let collisions = TargetExternalCollisions::default();
                let out = allowed_external_prefixes(
                    &canonical,
                    &shorthand,
                    Some(&collisions),
                    suite,
                )
                .expect("complete inventory");
                prop_assert_eq!(
                    out,
                    vec![canonical.clone(), shorthand.as_test_prefix().clone()]
                );
                let without_table =
                    allowed_external_prefixes(&canonical, &shorthand, None, suite)
                        .expect("no table");
                prop_assert_eq!(
                    without_table,
                    vec![canonical.clone(), shorthand.as_test_prefix().clone()]
                );

                let same_shorthand =
                    ExternalShorthand::from_segments(&[module.as_str(), suite_mod, owner.as_str()])
                        .expect("same shorthand");
                let dedup = allowed_external_prefixes(&canonical, &same_shorthand, None, suite)
                    .expect("deduplicated shorthand");
                prop_assert_eq!(dedup, vec![canonical.clone()]);

                let mut blocked_collisions = TargetExternalCollisions::default();
                blocked_collisions.unit.insert(shorthand.clone());
                blocked_collisions.property.insert(shorthand.clone());
                let blocked_out = allowed_external_prefixes(
                    &canonical,
                    &shorthand,
                    Some(&blocked_collisions),
                    suite,
                )
                .expect("blocked shorthand leaves canonical");
                prop_assert_eq!(blocked_out, vec![canonical.clone()]);

                let mut ambiguous = TargetExternalCollisions::default();
                ambiguous.ambiguous_canonicals.insert(canonical.clone());
                let amb_err = allowed_external_prefixes(
                    &canonical,
                    &shorthand,
                    Some(&ambiguous),
                    suite,
                )
                .expect_err("ambiguous canonical must fail");
                let is_ambiguous = matches!(
                    amb_err,
                    CoverageError::AmbiguousTestPrefix { canonical: seen }
                        if seen == *canonical.as_inner()
                );
                prop_assert!(is_ambiguous);
            }

            #[test]
            fn incomplete_all_disables_shorthand_without_rejecting_canonical(
                module in "mod_[a-z]{1,5}",
                owner in "fn_[a-z]{1,5}",
                suite in any::<SuiteClass>(),
            ) {
                let suite_mod = match suite {
                    SuiteClass::Unit => "tests",
                    SuiteClass::Property => "proptests",
                };
                let canonical =
                    TestPrefix::from_segments(&[module.as_str(), suite_mod, owner.as_str()])
                        .expect("valid canonical");
                let shorthand =
                    ExternalShorthand::from_segments(&[module.as_str(), owner.as_str()])
                        .expect("valid shorthand");
                let collisions = TargetExternalCollisions {
                    completeness: InventoryCompleteness::IncompleteAll,
                    ..TargetExternalCollisions::default()
                };
                let out = allowed_external_prefixes(
                    &canonical,
                    &shorthand,
                    Some(&collisions),
                    suite,
                )
                .expect("IncompleteAll preserves canonical");
                prop_assert_eq!(out, vec![canonical]);
            }

            #[test]
            fn incomplete_modules_rejects_failed_module_and_disables_other_shorthands(
                failed in "fail_[a-z]{1,5}",
                other in "ok_[a-z]{1,5}",
                owner in "fn_[a-z]{1,5}",
                suite in any::<SuiteClass>(),
            ) {
                let suite_mod = match suite {
                    SuiteClass::Unit => "tests",
                    SuiteClass::Property => "proptests",
                };
                let collisions = TargetExternalCollisions {
                    completeness: InventoryCompleteness::from_modules(vec![vec![failed.clone()]]),
                    ..TargetExternalCollisions::default()
                };
                let failed_canonical =
                    TestPrefix::from_segments(&[failed.as_str(), suite_mod, owner.as_str()])
                        .expect("failed canonical");
                let failed_shorthand =
                    ExternalShorthand::from_segments(&[failed.as_str(), owner.as_str()])
                        .expect("failed shorthand");
                let err = allowed_external_prefixes(
                    &failed_canonical,
                    &failed_shorthand,
                    Some(&collisions),
                    suite,
                )
                .expect_err("failed module canonical must be unverifiable");
                let unverifiable = matches!(
                    err,
                    CoverageError::UnverifiablePrefixUniqueness { canonical }
                        if canonical == *failed_canonical.as_inner()
                );
                prop_assert!(unverifiable);

                let other_canonical =
                    TestPrefix::from_segments(&[other.as_str(), suite_mod, owner.as_str()])
                        .expect("other canonical");
                let other_shorthand =
                    ExternalShorthand::from_segments(&[other.as_str(), owner.as_str()])
                        .expect("other shorthand");
                let out = allowed_external_prefixes(
                    &other_canonical,
                    &other_shorthand,
                    Some(&collisions),
                    suite,
                )
                .expect("disjoint module canonical allowed");
                prop_assert_eq!(out, vec![other_canonical]);

                let root_collisions = TargetExternalCollisions {
                    completeness: InventoryCompleteness::from_modules(vec![Vec::new()]),
                    ..TargetExternalCollisions::default()
                };
                let root_canonical = TestPrefix::from_segments(&[suite_mod, owner.as_str()])
                    .expect("root canonical");
                let root_shorthand =
                    ExternalShorthand::from_segments(&[owner.as_str()]).expect("root shorthand");
                let root_err = allowed_external_prefixes(
                    &root_canonical,
                    &root_shorthand,
                    Some(&root_collisions),
                    suite,
                )
                .expect_err("failed crate root must be unverifiable");
                let root_unverifiable = matches!(
                    root_err,
                    CoverageError::UnverifiablePrefixUniqueness { canonical }
                        if canonical == *root_canonical.as_inner()
                );
                prop_assert!(root_unverifiable);
            }
        }
    }

    mod strip_raw_segments {
        use super::super::strip_raw_segments;
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        proptest! {
            #![proptest_config(Config::with_cases(64))]
            #[test]
            fn idempotent_and_removes_segment_prefixes(
                first in "[a-z_]{1,8}",
                second in "[a-z_]{1,8}",
                raw_first in any::<bool>(),
                raw_second in any::<bool>(),
            ) {
                let seg_a = if raw_first { format!("r#{first}") } else { first.clone() };
                let seg_b = if raw_second { format!("r#{second}") } else { second.clone() };
                let input = format!("{seg_a}::{seg_b}");
                let expected = format!("{first}::{second}");
                let stripped = strip_raw_segments(&input);
                assert_eq!(stripped, expected);
                assert_eq!(strip_raw_segments(&stripped), stripped);
            }
        }
    }

    mod span_lines {
        #![expect(
            clippy::expect_used,
            reason = "non-empty lines yield a valid byte span"
        )]
        use super::super::{LineSpan, span_lines};
        use crate::FunctionSpan;
        use proptest::collection::vec as prop_vec;
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        proptest! {
            #![proptest_config(Config::with_cases(64))]
            #[test]
            fn monotonic_within_line_count(lines in prop_vec("[a-z]{1,8}", 1..8)) {
                let source = format!("{}\n", lines.join("\n"));
                let len = source.len();
                let span = FunctionSpan::new(0, len).expect("full span");
                let line_span = span_lines(&source, span);
                assert_eq!(*line_span.start(), 1);
                assert_eq!(*line_span.end(), lines.len());
            }

            #[test]
            fn line_span_enforces_one_based_order(start in 0usize..32, end in 0usize..32) {
                assert_eq!(LineSpan::try_new(start, end).is_ok(), start >= 1 && start <= end);
            }
        }
    }

    mod measure_spans {
        #![expect(clippy::expect_used, reason = "fixed test line spans are valid")]
        #![expect(
            clippy::indexing_slicing,
            reason = "test asserts single-element output before indexing"
        )]
        use super::super::test_support::sample_export;
        use super::super::{LineSpan, measure_spans};
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use serde_json::json;
        use std::path::Path;

        proptest! {
            #![proptest_config(Config::with_cases(64))]
            #[test]
            fn completeness_matches_positive_counts(
                fn_c in 0u64..3,
                reg_c in 0u64..3,
                t_c in 0u64..3,
                f_c in 0u64..3,
                line_c in 0u64..3,
            ) {
                let s1_2 = LineSpan::try_new(1, 2).expect("1..=2");
                let s2_4 = LineSpan::try_new(2, 4).expect("2..=4");
                let s30_35 = LineSpan::try_new(30, 35).expect("30..=35");
                assert_eq!(measure_spans(&json!({}), Path::new("/p.rs"), &[]), Vec::new());
                let missing = measure_spans(&json!({}), Path::new("/p.rs"), &[s1_2]);
                assert_eq!(missing.len(), 1);
                assert!(!missing[0].is_complete());
                let export = sample_export("/p.rs", fn_c, reg_c, t_c, f_c, line_c);
                let out = measure_spans(&export, Path::new("/p.rs"), &[s2_4, s30_35]);
                assert_eq!(out.len(), 2);
                let expected = fn_c > 0 && reg_c > 0 && t_c > 0 && f_c > 0 && line_c > 0;
                assert_eq!(out[0].is_complete(), expected);
                assert!(!out[1].is_complete());
            }
        }
    }

    mod run {
        use super::super::test_support::{
            check_end_to_end, check_fail_fast_stops_before_poisoned_client,
        };
        use super::super::{
            ClientPrefixes, FunctionIdentity, OwnerSuites, PackageName, TargetItem, TargetName,
            collect_client_jobs, index_file_spans,
        };
        use crate::FunctionSpan;
        use crate::workspace::{ExternalTestTargets, TargetKind};
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use std::path::Path;

        proptest! {
            #![proptest_config(Config::with_cases(1))]
            #[test]
            fn verifies_generated_branch_witness(value in 1i32..100i32) {
                check_end_to_end(value);
            }
        }

        proptest! {
            #![proptest_config(Config::with_cases(1))]
            #[test]
            fn fail_fast_stops_before_later_client_after_public_none(value in 1i32..100i32) {
                check_fail_fast_stops_before_poisoned_client(value);
            }
        }

        proptest! {
            #[test]
            #[expect(
                clippy::expect_used,
                reason = "generated ASCII identifiers always satisfy domain constructors"
            )]
            fn stops_scheduling_later_clients_at_public_none_under_fail_fast(
                first in "fn_a_[a-z]{1,4}",
                later in "fn_b_[a-z]{1,4}",
            ) {
                let root = Path::new("/repo");
                let pkg = PackageName::try_new(String::from("demo")).expect("pkg");
                let tgt = TargetName::try_new(String::from("demo")).expect("tgt");
                let source = "pub fn a() {}\nfn b() {}\npub fn c() {}\npub fn d() {}\n";
                let span = FunctionSpan::new(0, 13).expect("span");

                let first_client =
                    ClientPrefixes::from_contract::<&str, _>(&[], &[first.as_str()]).expect("first");
                let later_client =
                    ClientPrefixes::from_contract::<&str, _>(&[], &[later.as_str()]).expect("later");
                let first_suites = OwnerSuites::Public(Some(first_client.clone()));
                let helper_suites = OwnerSuites::Private(vec![later_client.clone()]);
                let shim_suites = OwnerSuites::Public(None);
                let later_suites = OwnerSuites::Public(Some(later_client));

                let id_first = FunctionIdentity::try_new(first).expect("first id");
                let id_helper = FunctionIdentity::try_new(String::from("helper")).expect("helper");
                let id_shim = FunctionIdentity::try_new(String::from("shim")).expect("shim");
                let id_later = FunctionIdentity::try_new(later).expect("later id");

                let file =
                    super::super::SourcePath::try_new(String::from("src/lib.rs")).expect("file");
                let make = |identity, suites| TargetItem {
                    external_targets: ExternalTestTargets::default(),
                    file: &file,
                    identity,
                    package: &pkg,
                    source,
                    span,
                    suites,
                    target_kind: TargetKind::Lib,
                    target_name: &tgt,
                };
                let items = [
                    make(&id_first, &first_suites),
                    make(&id_helper, &helper_suites),
                    make(&id_shim, &shim_suites),
                    make(&id_later, &later_suites),
                ];
                let spans = index_file_spans(root, &items);

                let fast_jobs = collect_client_jobs(root, &spans, &items, true);
                prop_assert_eq!(fast_jobs.len(), 1);
                prop_assert_eq!(
                    fast_jobs.first().map(|job| &job.key.prefixes),
                    Some(&first_client)
                );

                let full_jobs = collect_client_jobs(root, &spans, &items, false);
                prop_assert_eq!(full_jobs.len(), 2);
            }
        }

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            #[expect(
                clippy::expect_used,
                reason = "generated lowercase stems produce valid client prefixes and JSON serialization is infallible"
            )]
            fn measure_private_item_derives_consistent_client_arrays_for_generated_clients(
                stem in "[a-z]{1,6}",
                include_both in any::<bool>(),
                include_unit in any::<bool>(),
                include_prop in any::<bool>(),
                include_comb in any::<bool>(),
            ) {
                use super::super::{
                    AxisCoverage, BTreeMap, ClientKey, ClientMetrics, FunctionHit, Metrics,
                    measure_private_item,
                };
                use crate::workspace::TargetKey;
                use serde_json::json;

                let complete = Metrics {
                    branches: AxisCoverage::try_new(0, 1).expect("branches"),
                    function: FunctionHit::Hit,
                    lines: AxisCoverage::try_new(0, 1).expect("lines"),
                    regions: AxisCoverage::try_new(0, 1).expect("regions"),
                };
                let partial = Metrics {
                    branches: AxisCoverage::try_new(1, 1).expect("branches"),
                    function: FunctionHit::Hit,
                    lines: AxisCoverage::try_new(1, 1).expect("lines"),
                    regions: AxisCoverage::try_new(1, 1).expect("regions"),
                };
                let metrics_for = |unit_ok: bool, prop_ok: bool, comb_ok: bool| ClientMetrics {
                    combined: Some(vec![if comb_ok { complete } else { partial }]),
                    property: (
                        Vec::new(),
                        Some(vec![if prop_ok { complete } else { partial }]),
                    ),
                    property_collapsed: Vec::new(),
                    unit: (
                        Vec::new(),
                        Some(vec![if unit_ok { complete } else { partial }]),
                    ),
                    unit_collapsed: Vec::new(),
                };

                let root = Path::new("/repo");
                let pkg = PackageName::try_new("pkg".to_owned()).expect("pkg");
                let tgt = TargetName::try_new("pkg".to_owned()).expect("tgt");
                let file =
                    super::super::SourcePath::try_new("src/lib.rs".to_owned()).expect("file");
                let id = FunctionIdentity::try_new("helper".to_owned()).expect("id");
                let names = [
                    format!("{stem}_both"),
                    format!("{stem}_unit"),
                    format!("{stem}_prop"),
                    format!("{stem}_comb"),
                    format!("{stem}_none"),
                ];
                let flags = [
                    (include_both, include_both, include_both),
                    (include_unit, false, false),
                    (false, include_prop, false),
                    (false, false, include_comb),
                    (false, false, false),
                ];
                let mut clients = Vec::new();
                let mut cache = BTreeMap::new();
                let mut expected_covering = Vec::new();
                let mut expected_unit = Vec::new();
                let mut expected_prop = Vec::new();
                let mut expected_comb = Vec::new();
                for (name, (unit_ok, prop_ok, comb_ok)) in names.iter().zip(flags) {
                    let prefixes =
                        ClientPrefixes::from_contract::<&str, _>(&[], &[name.as_str()])
                            .expect("client prefixes");
                    if unit_ok && prop_ok {
                        expected_covering.push(prefixes.unit().as_inner().clone());
                    }
                    if unit_ok {
                        expected_unit.push(prefixes.unit().as_inner().clone());
                    }
                    if prop_ok {
                        expected_prop.push(prefixes.property().as_inner().clone());
                    }
                    if comb_ok {
                        expected_comb.push(prefixes.unit().as_inner().clone());
                    }
                    cache.insert(
                        ClientKey {
                            file: root.join(&file),
                            prefixes: prefixes.clone(),
                            target: TargetKey::new(pkg.clone(), TargetKind::Lib, tgt.clone()),
                        },
                        metrics_for(unit_ok, prop_ok, comb_ok),
                    );
                    clients.push(prefixes);
                }

                let suites = OwnerSuites::Private(clients.clone());
                let source = "fn helper() {}\n";
                let item = TargetItem {
                    external_targets: ExternalTestTargets::default(),
                    file: &file,
                    identity: &id,
                    package: &pkg,
                    source,
                    span: FunctionSpan::new(0, source.len()).expect("span"),
                    suites: &suites,
                    target_kind: TargetKind::Lib,
                    target_name: &tgt,
                };
                let measured = measure_private_item(root, &item, &clients, 0, &cache)
                    .expect("measure private item");
                let mut reversed_with_dup: Vec<_> = clients.iter().rev().cloned().collect();
                reversed_with_dup.push(clients.first().expect("first client").clone());
                let measured_deduped =
                    measure_private_item(root, &item, &reversed_with_dup, 0, &cache)
                        .expect("measure reversed private item");
                prop_assert_eq!(&measured_deduped, &measured);
                prop_assert_eq!(measured.passed(), include_both);
                prop_assert_eq!(measured.combined_passed(), include_both || include_comb);
                let wire = serde_json::to_value(&measured).expect("serialize measured row");
                prop_assert_eq!(wire.get("covering_clients"), Some(&json!(expected_covering)));
                prop_assert_eq!(wire.get("unit_clients"), Some(&json!(expected_unit)));
                prop_assert_eq!(wire.get("property_clients"), Some(&json!(expected_prop)));
                prop_assert_eq!(wire.get("combined_clients"), Some(&json!(expected_comb)));
            }
        }
    }

    mod run_tests {
        use super::super::test_support::{check_aggregate_collision_labels, check_aggregate_tests};
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        proptest! {
            #![proptest_config(Config::with_cases(1))]
            #[test]
            fn verifies_generated_aggregate_witness(value in 1i32..100i32) {
                check_aggregate_tests(value);
            }
        }

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn qualifies_generated_colliding_and_singleton_identities(
                shared in "shared_[a-z]{1,6}",
                unique in "unique_[a-z]{1,6}",
            ) {
                check_aggregate_collision_labels(&shared, &unique);
            }
        }
    }

    mod binary_role {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::coverage::BinaryRole;
                    use proptest::prelude::*;
                    use proptest::test_runner::Config;

                    proptest! {
                        #![proptest_config(Config::with_cases(16))]
                        #[test]
                        fn matches_expected_role_description(context in "[a-z]{1,8}") {
                            let expected_roles = [
                                (BinaryRole::CompiledTest, "compiled test binary"),
                                (
                                    BinaryRole::CoverageClient,
                                    "instrumented binary for coverage client",
                                ),
                                (BinaryRole::ExternalTest, "built external test binary"),
                                (
                                    BinaryRole::LlvmCovExport,
                                    "instrumented binary for llvm-cov export",
                                ),
                                (BinaryRole::ProductionTest, "built production test binary"),
                            ];
                            for (role, expected) in expected_roles {
                                prop_assert_eq!(role.to_string(), expected);
                                prop_assert_eq!(
                                    format!("{context}:{role}"),
                                    format!("{context}:{expected}")
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod bin_exe_env {
        #![expect(
            clippy::expect_used,
            reason = "generated non-empty package IDs are valid"
        )]
        use super::super::bin_exe_env;
        use crate::execution::PackageId;
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use serde_json::json;

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn formats_cargo_bin_exe_key_only_for_matching_non_test_binary(
                pkg_raw in "[a-z]{2,8}",
                bin_name in "[a-z][a-z0-9_-]{0,8}",
            ) {
                let pkg = PackageId::try_new(pkg_raw.clone()).expect("pkg id");
                let exe = format!("/target/debug/{bin_name}");
                let records = vec![
                    json!({
                        "reason": "build-script-executed",
                        "package_id": pkg_raw,
                        "profile": { "test": false },
                        "target": { "kind": ["bin"], "name": format!("wrong_reason_{bin_name}") },
                        "executable": format!("/target/debug/wrong_reason_{bin_name}"),
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": pkg_raw,
                        "profile": { "test": false },
                        "target": { "kind": ["bin"], "name": bin_name },
                        "executable": exe,
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": pkg_raw,
                        "profile": { "test": false },
                        "target": { "kind": ["bin"], "name": bin_name },
                        "executable": null,
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": pkg_raw,
                        "profile": { "test": false },
                        "target": { "kind": ["bin"] },
                        "executable": "/target/debug/nameless",
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": pkg_raw,
                        "profile": { "test": false },
                        "target": { "kind": ["lib"], "name": bin_name },
                        "executable": "/target/debug/lib.rlib",
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": pkg_raw,
                        "profile": { "test": true },
                        "target": { "kind": ["bin"], "name": bin_name },
                        "executable": "/target/debug/deps/test-bin",
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": format!("{pkg_raw}-other"),
                        "profile": { "test": false },
                        "target": { "kind": ["bin"], "name": bin_name },
                        "executable": "/target/debug/wrong",
                    }),
                ];
                prop_assert_eq!(bin_exe_env(&records, None), Vec::new());
                prop_assert_eq!(
                    bin_exe_env(&records, Some(&pkg)),
                    vec![(format!("CARGO_BIN_EXE_{bin_name}"), exe)]
                );
            }
        }
    }

    mod build_script_env {
        #![expect(
            clippy::expect_used,
            reason = "generated non-empty package IDs are valid"
        )]
        use super::super::build_script_env;
        use crate::execution::PackageId;
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use serde_json::json;

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn preserves_emitted_key_value_pairs_for_matching_package_only(
                pkg_raw in "[a-z]{2,8}",
                key in "[A-Z]{2,8}",
                val in "[a-z0-9_]{1,12}",
            ) {
                let pkg = PackageId::try_new(pkg_raw.clone()).expect("pkg id");
                let records = vec![
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": pkg_raw,
                        "env": [["WRONG_REASON", "ignored"]],
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": pkg_raw,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": pkg_raw,
                        "env": [[key, val], ["UNPAIRED"], ["NON_STR", false], "bad"],
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": format!("{pkg_raw}-other"),
                        "env": [["OTHER_KEY", "wrong"]],
                    }),
                ];
                prop_assert_eq!(build_script_env(&records, None), Vec::new());
                prop_assert_eq!(build_script_env(&records, Some(&pkg)), vec![(key, val)]);
            }
        }
    }

    mod build_script_linked_paths {
        #![expect(
            clippy::expect_used,
            reason = "generated subdirectory names form valid temporary paths"
        )]
        use super::super::build_script_linked_paths;
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use serde_json::json;
        use std::fs;
        use std::path::PathBuf;

        proptest! {
            #![proptest_config(Config::with_cases(8))]
            #[test]
            fn strips_kind_prefix_and_keeps_only_target_local_dirs(sub in "[a-z]{2,8}") {
                let dir = tempfile::tempdir().expect("tempdir");
                let target = dir.path().join("target");
                let missing_target = dir.path().join(format!("missing_{sub}"));
                let native_linked = target.join(format!("native_{sub}"));
                let bare_linked = target.join(format!("bare_{sub}"));
                let wrong_reason_linked = target.join(format!("wrong_reason_{sub}"));
                let absent_linked = target.join(format!("absent_{sub}"));
                let outside = dir.path().join("outside");
                fs::create_dir_all(&native_linked).expect("mkdir native linked");
                fs::create_dir_all(&bare_linked).expect("mkdir bare linked");
                fs::create_dir_all(&wrong_reason_linked).expect("mkdir wrong reason linked");
                fs::create_dir_all(&outside).expect("mkdir outside");
                let records = vec![
                    json!({
                        "reason": "compiler-artifact",
                        "linked_paths": [wrong_reason_linked.display().to_string()],
                    }),
                    json!({
                        "reason": "build-script-executed",
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "linked_paths": [
                            false,
                            "",
                            "native=",
                            absent_linked.display().to_string(),
                            format!("native={}", native_linked.display()),
                            bare_linked.display().to_string(),
                            bare_linked.display().to_string(),
                            outside.display().to_string(),
                        ],
                    }),
                ];
                prop_assert_eq!(
                    build_script_linked_paths(&records, &missing_target),
                    Vec::<PathBuf>::new()
                );
                prop_assert_eq!(
                    build_script_linked_paths(&records, &target),
                    vec![
                        native_linked.canonicalize().expect("canonical native linked"),
                        bare_linked.canonicalize().expect("canonical bare linked"),
                    ]
                );
            }
        }
    }

    mod package_cargo_env {
        #![expect(
            clippy::expect_used,
            reason = "CARGO env var and temporary manifest fixtures must be available"
        )]
        use super::super::package_cargo_env;
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use serde_json::json;
        use std::env;
        use std::fs;
        use std::path::PathBuf;

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn selects_matching_manifest_among_same_name_packages_with_authors(
                pkg in "[a-z]{2,8}",
                major in 0u8..20u8,
                minor in 0u8..20u8,
                patch in 0u8..20u8,
                author_a in "[A-Z][a-z]{2,8}",
                author_b in "[A-Z][a-z]{2,8}",
                license in "[A-Z]{2,6}",
            ) {
                let cargo_bin = env::var("CARGO").expect("CARGO must be set by cargo test");
                let dir = PathBuf::from(format!("/repo/{pkg}"));
                let manifest = dir.join("Cargo.toml");
                let version = format!("{major}.{minor}.{patch}");
                let project = json!({
                    "packages": [
                        {
                            "name": pkg,
                            "manifest_path": format!("/repo/shadow_{pkg}/Cargo.toml"),
                            "version": "99.99.99",
                            "authors": ["Wrong"],
                            "license": "WRONG",
                        },
                        {
                            "name": pkg,
                            "manifest_path": manifest,
                            "version": version,
                            "authors": [author_a, author_b],
                            "license": license,
                        }
                    ]
                });
                let vars = package_cargo_env(Some(&project), &pkg, &manifest, &dir);
                let expected = vec![
                    (String::from("CARGO"), cargo_bin),
                    (String::from("CARGO_MANIFEST_DIR"), dir.to_string_lossy().into_owned()),
                    (String::from("CARGO_MANIFEST_PATH"), manifest.to_string_lossy().into_owned()),
                    (String::from("CARGO_PKG_NAME"), pkg),
                    (String::from("CARGO_PKG_VERSION"), version),
                    (String::from("CARGO_PKG_VERSION_MAJOR"), major.to_string()),
                    (String::from("CARGO_PKG_VERSION_MINOR"), minor.to_string()),
                    (String::from("CARGO_PKG_VERSION_PATCH"), patch.to_string()),
                    (String::from("CARGO_PKG_VERSION_PRE"), String::new()),
                    (String::from("CARGO_PKG_AUTHORS"), format!("{author_a}:{author_b}")),
                    (String::from("CARGO_PKG_DESCRIPTION"), String::new()),
                    (String::from("CARGO_PKG_HOMEPAGE"), String::new()),
                    (String::from("CARGO_PKG_REPOSITORY"), String::new()),
                    (String::from("CARGO_PKG_LICENSE"), license),
                    (String::from("CARGO_PKG_LICENSE_FILE"), String::new()),
                    (String::from("CARGO_PKG_README"), String::new()),
                    (String::from("CARGO_PKG_RUST_VERSION"), String::new()),
                ];
                prop_assert_eq!(vars, expected);
            }

            #[test]
            fn falls_back_to_matching_package_name_when_manifest_path_differs(
                pkg in "[a-z]{2,8}",
                major in 0u8..20u8,
                minor in 0u8..20u8,
                patch in 0u8..20u8,
                license in "[A-Z]{2,6}",
            ) {
                let cargo_bin = env::var("CARGO").expect("CARGO must be set by cargo test");
                let alt_dir = PathBuf::from(format!("/alt/{pkg}"));
                let alt_manifest = alt_dir.join("Cargo.toml");
                let version = format!("{major}.{minor}.{patch}");
                let project = json!({
                    "packages": [
                        {
                            "name": format!("{pkg}_other"),
                            "manifest_path": format!("/repo/{pkg}_other/Cargo.toml"),
                            "version": "99.99.99",
                            "license": "WRONG",
                        },
                        {
                            "name": pkg,
                            "manifest_path": format!("/repo/{pkg}/Cargo.toml"),
                            "version": version,
                            "license": license,
                        }
                    ]
                });
                let vars = package_cargo_env(Some(&project), &pkg, &alt_manifest, &alt_dir);
                let expected = vec![
                    (String::from("CARGO"), cargo_bin),
                    (String::from("CARGO_MANIFEST_DIR"), alt_dir.to_string_lossy().into_owned()),
                    (String::from("CARGO_MANIFEST_PATH"), alt_manifest.to_string_lossy().into_owned()),
                    (String::from("CARGO_PKG_NAME"), pkg),
                    (String::from("CARGO_PKG_VERSION"), version),
                    (String::from("CARGO_PKG_VERSION_MAJOR"), major.to_string()),
                    (String::from("CARGO_PKG_VERSION_MINOR"), minor.to_string()),
                    (String::from("CARGO_PKG_VERSION_PATCH"), patch.to_string()),
                    (String::from("CARGO_PKG_VERSION_PRE"), String::new()),
                    (String::from("CARGO_PKG_DESCRIPTION"), String::new()),
                    (String::from("CARGO_PKG_HOMEPAGE"), String::new()),
                    (String::from("CARGO_PKG_REPOSITORY"), String::new()),
                    (String::from("CARGO_PKG_LICENSE"), license),
                    (String::from("CARGO_PKG_LICENSE_FILE"), String::new()),
                    (String::from("CARGO_PKG_README"), String::new()),
                    (String::from("CARGO_PKG_RUST_VERSION"), String::new()),
                ];
                prop_assert_eq!(vars, expected);
            }

            #[test]
            fn reads_manifest_when_project_is_none_or_unmatched(
                pkg in "[a-z]{2,8}",
                major in 0u8..20u8,
                minor in 0u8..20u8,
                patch in 0u8..20u8,
                license in "[A-Z]{2,6}",
            ) {
                let cargo_bin = env::var("CARGO").expect("CARGO must be set by cargo test");
                let dir = tempfile::tempdir().expect("tempdir");
                let manifest = dir.path().join("Cargo.toml");
                let version = format!("{major}.{minor}.{patch}");
                fs::write(
                    &manifest,
                    format!("[package]\nname = \"{pkg}\"\nversion = \"{version}\"\nlicense = \"{license}\"\n"),
                )
                .expect("write Cargo.toml");
                let unmatched = json!({
                    "packages": [{
                        "name": format!("{pkg}_other"),
                        "manifest_path": "/repo/other/Cargo.toml",
                        "version": "99.99.99",
                        "license": "WRONG",
                    }]
                });
                let expected = vec![
                    (String::from("CARGO"), cargo_bin),
                    (String::from("CARGO_MANIFEST_DIR"), dir.path().to_string_lossy().into_owned()),
                    (String::from("CARGO_MANIFEST_PATH"), manifest.to_string_lossy().into_owned()),
                    (String::from("CARGO_PKG_NAME"), pkg.clone()),
                    (String::from("CARGO_PKG_VERSION"), version),
                    (String::from("CARGO_PKG_VERSION_MAJOR"), major.to_string()),
                    (String::from("CARGO_PKG_VERSION_MINOR"), minor.to_string()),
                    (String::from("CARGO_PKG_VERSION_PATCH"), patch.to_string()),
                    (String::from("CARGO_PKG_VERSION_PRE"), String::new()),
                    (String::from("CARGO_PKG_DESCRIPTION"), String::new()),
                    (String::from("CARGO_PKG_HOMEPAGE"), String::new()),
                    (String::from("CARGO_PKG_REPOSITORY"), String::new()),
                    (String::from("CARGO_PKG_LICENSE"), license),
                    (String::from("CARGO_PKG_LICENSE_FILE"), String::new()),
                    (String::from("CARGO_PKG_README"), String::new()),
                    (String::from("CARGO_PKG_RUST_VERSION"), String::new()),
                ];
                prop_assert_eq!(&package_cargo_env(None, &pkg, &manifest, dir.path()), &expected);
                prop_assert_eq!(
                    &package_cargo_env(Some(&unmatched), &pkg, &manifest, dir.path()),
                    &expected
                );
            }

            #[test]
            fn omits_version_vars_when_matched_package_has_no_version(
                pkg in "[a-z]{2,8}",
                license in "[A-Z]{2,6}",
            ) {
                let cargo_bin = env::var("CARGO").expect("CARGO must be set by cargo test");
                let dir = PathBuf::from(format!("/repo/{pkg}"));
                let manifest = dir.join("Cargo.toml");
                let project = json!({
                    "packages": [{
                        "name": pkg,
                        "manifest_path": manifest,
                        "license": license,
                    }]
                });
                let vars = package_cargo_env(Some(&project), &pkg, &manifest, &dir);
                let expected = vec![
                    (String::from("CARGO"), cargo_bin),
                    (String::from("CARGO_MANIFEST_DIR"), dir.to_string_lossy().into_owned()),
                    (String::from("CARGO_MANIFEST_PATH"), manifest.to_string_lossy().into_owned()),
                    (String::from("CARGO_PKG_NAME"), pkg),
                    (String::from("CARGO_PKG_DESCRIPTION"), String::new()),
                    (String::from("CARGO_PKG_HOMEPAGE"), String::new()),
                    (String::from("CARGO_PKG_REPOSITORY"), String::new()),
                    (String::from("CARGO_PKG_LICENSE"), license),
                    (String::from("CARGO_PKG_LICENSE_FILE"), String::new()),
                    (String::from("CARGO_PKG_README"), String::new()),
                    (String::from("CARGO_PKG_RUST_VERSION"), String::new()),
                ];
                prop_assert_eq!(vars, expected);
            }

            #[test]
            fn defaults_cargo_env_to_cargo_when_unset(pkg in "[a-z]{2,8}") {
                use std::process::Command;

                const PROBE: &str = "coverage::test_support::assert_unset_cargo_defaults_to_cargo";

                let out = Command::new(env::current_exe().expect("test binary"))
                    .args(["--exact", PROBE, "--ignored"])
                    .env_remove("CARGO")
                    .env("RTI_TEST_PKG_NAME", &pkg)
                    .output()
                    .expect("run unset CARGO probe");
                prop_assert!(
                    out.status.success(),
                    "unset CARGO probe failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }
        }
    }
}
