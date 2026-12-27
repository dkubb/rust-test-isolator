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

use crate::checkout::Checkout;
use crate::workspace::{TargetKind, graph::external_suite_prefixes};
use crate::{FunctionSpan, Journal};
use alloc::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use anyhow::{Context as _, Result, ensure};
use core::iter::repeat_with;
use core::num::NonZeroUsize;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use serde_json::{Value, json};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;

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
    /// Optional external `[[test]]` target supplying black-box property tests.
    pub external_property_target: Option<&'item str>,
    /// Optional external `[[test]]` target supplying black-box unit tests.
    pub external_unit_target: Option<&'item str>,
    /// Workspace-relative source file.
    pub file: &'item Path,
    /// Full source-level identity.
    pub identity: &'item str,
    /// Owning Cargo package name.
    pub package: &'item str,
    /// Property test prefixes immediately above test leaf names.
    pub property_prefixes: &'item [String],
    /// Whether this function is public (must stand alone) or private (covered via >= 1 public client).
    pub public: bool,
    /// Exact UTF-8 source text of `file`.
    pub source: &'item str,
    /// Byte span of the function declaration inside `source`.
    pub span: FunctionSpan,
    /// Cargo target kind.
    pub target_kind: TargetKind,
    /// Cargo target name.
    pub target_name: &'item str,
    /// Unit test prefixes immediately above test leaf names.
    pub unit_prefixes: &'item [String],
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
    /// Per-function JSON coverage rows.
    pub rows: Vec<Value>,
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

/// Compiled instrumented test executable and its runtime environment.
struct InstrumentedBinary {
    /// Dynamic-library search path matching Cargo's test runner.
    library_path: OsString,
    /// Owning package directory used as child working directory.
    package_dir: PathBuf,
    /// Absolute path to the instrumented test binary.
    path: PathBuf,
    /// Exact test names reported by `--list --format terse`.
    tests: BTreeSet<String>,
}

/// Per-axis coverage counts for one function's source span.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "exposed within the crate for unit and property verification"
)]
pub(crate) struct Metrics {
    /// Branch edges missed (`true` or `false` count equal to zero).
    pub branches_missed: usize,
    /// Total branch edges (2 per branch region).
    pub branches_total: usize,
    /// Monomorphized function groups missed.
    pub functions_missed: usize,
    /// Monomorphized function groups observed in span (at least 1).
    pub functions_total: usize,
    /// Executable lines missed.
    pub lines_missed: usize,
    /// Executable lines observed in span.
    pub lines_total: usize,
    /// Code regions missed.
    pub regions_missed: usize,
    /// Code regions observed in span.
    pub regions_total: usize,
}

impl Metrics {
    /// Whether every measured axis has zero misses.
    pub(crate) const fn is_complete(self) -> bool {
        self.functions_missed == 0
            && self.lines_missed == 0
            && self.regions_missed == 0
            && self.branches_missed == 0
    }

    /// Render the four coverage axes as JSON.
    pub(crate) fn to_json(self) -> Value {
        json!({
            "functions": {"total": self.functions_total, "missed": self.functions_missed},
            "lines": {"total": self.lines_total, "missed": self.lines_missed},
            "regions": {"total": self.regions_total, "missed": self.regions_missed},
            "branches": {"total": self.branches_total, "missed": self.branches_missed},
        })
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
fn resolve_llvm_tools(root: &Path) -> Result<LlvmTools> {
    let toolchain = env::var_os("RTI_COVERAGE_TOOLCHAIN")
        .unwrap_or_else(|| OsString::from(DEFAULT_COVERAGE_TOOLCHAIN));
    let sysroot_out = Command::new("rustc")
        .current_dir(root)
        .env("RUSTUP_TOOLCHAIN", &toolchain)
        .args(["--print", "sysroot"])
        .output()?;
    ensure!(
        sysroot_out.status.success(),
        "rustc --print sysroot failed for coverage toolchain: {}",
        diagnostic(&sysroot_out)
    );
    let sysroot_raw = String::from_utf8(sysroot_out.stdout)?;
    let sysroot = sysroot_raw.trim();

    let version_out = Command::new("rustc")
        .current_dir(root)
        .env("RUSTUP_TOOLCHAIN", &toolchain)
        .arg("-vV")
        .output()?;
    ensure!(
        version_out.status.success(),
        "rustc -vV failed for coverage toolchain: {}",
        diagnostic(&version_out)
    );
    let version_text = String::from_utf8(version_out.stdout)?;
    let host = version_text
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::trim)
        .context("rustc -vV omitted host triple")?;
    let bin_dir = Path::new(sysroot)
        .join("lib/rustlib")
        .join(host)
        .join("bin");
    let profdata = bin_dir.join("llvm-profdata");
    let cov = bin_dir.join("llvm-cov");
    ensure!(
        profdata.is_file() && cov.is_file(),
        "missing llvm-tools-preview in {} (install with `rustup component add llvm-tools-preview --toolchain {}`)",
        bin_dir.display(),
        toolchain.to_string_lossy()
    );
    Ok(LlvmTools {
        cov,
        profdata,
        toolchain,
    })
}

/// Build the dynamic-library search path for an instrumented test executable.
fn dynamic_library_path(root: &Path, binary: &Path, toolchain: &OsStr) -> Result<OsString> {
    let output = Command::new("rustc")
        .current_dir(root)
        .env("RUSTUP_TOOLCHAIN", toolchain)
        .args(["--print", "target-libdir", "--print", "sysroot"])
        .output()?;
    ensure!(
        output.status.success(),
        "rustc could not report coverage library directories: {}",
        diagnostic(&output)
    );
    let text = String::from_utf8(output.stdout)?;
    let mut lines = text.lines();
    let target_libdir = lines
        .next()
        .filter(|line| !line.is_empty())
        .context("rustc returned an empty target-libdir")?;
    let sysroot = lines
        .next()
        .filter(|line| !line.is_empty())
        .context("rustc returned an empty sysroot")?;
    let mut paths = Vec::new();
    if let Some(deps) = binary.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        paths.push(deps.to_path_buf());
    }
    paths.push(PathBuf::from(target_libdir));
    paths.push(Path::new(sysroot).join("lib"));
    if let Some(existing) = env::var_os(DYNAMIC_LIBRARY_PATH) {
        paths.extend(env::split_paths(&existing));
    }
    Ok(env::join_paths(paths)?)
}

/// List all test names inside an instrumented test executable.
fn list_instrumented_tests(
    binary_path: &Path,
    package_dir: &Path,
    library_path: &OsStr,
    target_name: &str,
) -> Result<BTreeSet<String>> {
    let list_out = Command::new(binary_path)
        .current_dir(package_dir)
        .env(DYNAMIC_LIBRARY_PATH, library_path)
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .env("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1")
        .args(["--list", "--format", "terse"])
        .output()?;
    ensure!(
        list_out.status.success(),
        "instrumented test listing failed for {target_name}: {}",
        diagnostic(&list_out)
    );
    let mut tests = BTreeSet::new();
    for row in String::from_utf8(list_out.stdout)?.lines() {
        if let Some((name, "test")) = row.rsplit_once(": ")
            && !name.is_empty()
        {
            tests.insert(name.to_owned());
        }
    }
    Ok(tests)
}

/// Which Cargo test target produces an instrumented executable.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum BinarySpec<'spec> {
    /// Standalone external `[[test]]` binary (for example `tests/unit.rs` or `tests/property.rs`).
    ExternalTest(&'spec str),
    /// Library or binary target's built-in unit test harness (`--lib` or `--bin`).
    Production(TargetKind, &'spec str),
}

/// Compile one Cargo test target with LLVM source-based branch coverage enabled.
fn build_instrumented(
    checkout: &Checkout,
    cov_target: &Path,
    tools: &LlvmTools,
    package: &str,
    spec: BinarySpec<'_>,
) -> Result<InstrumentedBinary> {
    let root = checkout.root();
    let mut command = Command::new("cargo");
    command
        .current_dir(root)
        .env("RUSTUP_TOOLCHAIN", &tools.toolchain)
        .env("CARGO_TARGET_DIR", cov_target)
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env(
            "RUSTFLAGS",
            "-C instrument-coverage -Z coverage-options=branch",
        )
        .args([
            "test",
            "--no-run",
            "--all-features",
            "--message-format=json-render-diagnostics",
            "--package",
            package,
        ]);
    let (target_name, expected_kind) = match spec {
        BinarySpec::ExternalTest(test_name) => {
            command.args(["--test", test_name]);
            (test_name, "test")
        }
        BinarySpec::Production(TargetKind::Bin, name) => {
            command.args(["--bin", name]);
            (name, TargetKind::Bin.as_str())
        }
        BinarySpec::Production(kind, name) => {
            command.arg("--lib");
            (name, kind.as_str())
        }
    };
    let output = checkout
        .run(&mut command, &[])
        .map_err(anyhow::Error::msg)?;
    if !output.status.success() {
        let detail = build_diagnostic(&output);
        let hint = if detail.contains("rust-version") || detail.contains("requires rustc") {
            format!(
                " (coverage toolchain `{}` is older than workspace MSRV; set RTI_COVERAGE_TOOLCHAIN to a compatible nightly)",
                tools.toolchain.to_string_lossy()
            )
        } else {
            String::new()
        };
        anyhow::bail!("instrumented build failed for {package}/{target_name}{hint}: {detail}");
    }
    let stdout = String::from_utf8(output.stdout)?;
    let records: Vec<Value> = stdout
        .lines()
        .filter(|row| row.starts_with('{'))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    let mut artifacts = records.iter().filter(|record| {
        record.get("reason").and_then(Value::as_str) == Some("compiler-artifact")
            && record.pointer("/profile/test").and_then(Value::as_bool) == Some(true)
            && record.pointer("/target/name").and_then(Value::as_str) == Some(target_name)
            && record
                .pointer("/target/kind")
                .and_then(Value::as_array)
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == expected_kind))
            && record.get("executable").and_then(Value::as_str).is_some()
    });
    let artifact = artifacts.next().with_context(|| {
        format!("Cargo did not emit instrumented test binary for {target_name}")
    })?;
    ensure!(
        artifacts.next().is_none(),
        "ambiguous instrumented test artifact for {target_name}"
    );
    let path = PathBuf::from(
        artifact
            .get("executable")
            .and_then(Value::as_str)
            .context("invalid instrumented executable path")?,
    );
    let package_dir = Path::new(
        artifact
            .get("manifest_path")
            .and_then(Value::as_str)
            .context("missing artifact manifest_path")?,
    )
    .parent()
    .context("manifest_path has no parent")?
    .to_owned();
    let library_path = dynamic_library_path(root, &path, &tools.toolchain)?;
    let tests = list_instrumented_tests(&path, &package_dir, &library_path, target_name)?;
    Ok(InstrumentedBinary {
        library_path,
        package_dir,
        path,
        tests,
    })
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

/// Select exact single-leaf test names matching any prefix.
#[expect(
    clippy::redundant_pub_crate,
    reason = "exposed within the crate for unit and property verification"
)]
pub(crate) fn matching_tests(all: &BTreeSet<String>, prefixes: &[String]) -> Vec<String> {
    all.iter()
        .filter(|name| {
            let normalized = strip_raw_segments(name);
            prefixes.iter().any(|prefix| {
                normalized
                    .strip_prefix(prefix.trim_end_matches("::"))
                    .and_then(|rest| rest.strip_prefix("::"))
                    .is_some_and(|leaf| !leaf.is_empty() && !leaf.contains("::"))
            })
        })
        .cloned()
        .collect()
}

/// Convert a UTF-8 byte span into inclusive 1-based `(start_line, end_line)`.
#[expect(
    clippy::redundant_pub_crate,
    reason = "exposed within the crate for unit and property verification"
)]
pub(crate) fn span_lines(source: &str, span: FunctionSpan) -> (usize, usize) {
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
    (start_line, end_line)
}

/// Run exact test names against an instrumented binary and write a `.profraw` file.
fn run_suite_profile(binary: &InstrumentedBinary, tests: &[String], profraw: &Path) -> Result<()> {
    let mut command = Command::new(&binary.path);
    command
        .current_dir(&binary.package_dir)
        .env(DYNAMIC_LIBRARY_PATH, &binary.library_path)
        .env("LLVM_PROFILE_FILE", profraw)
        .env("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1")
        .args(["--exact", "--test-threads=1"])
        .args(tests);
    if env::var_os("PROPTEST_RNG_SEED").is_none() {
        command.env("PROPTEST_RNG_SEED", "0");
    }
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "coverage test execution failed ({tests:?}): {}",
        diagnostic(&output)
    );
    Ok(())
}

/// Merge one or more `.profraw` files and export LLVM JSON coverage for `abs_file`.
fn export_profile_json(
    tools: &LlvmTools,
    profraws: &[&Path],
    profdata: &Path,
    binaries: &[&Path],
    abs_file: &Path,
) -> Result<Value> {
    let mut merge = Command::new(&tools.profdata);
    merge.args(["merge", "-sparse"]);
    for raw in profraws {
        merge.arg(raw);
    }
    merge.arg("-o").arg(profdata);
    let merge_out = merge.output()?;
    ensure!(
        merge_out.status.success(),
        "llvm-profdata merge failed: {}",
        diagnostic(&merge_out)
    );
    let (primary, extras) = binaries
        .split_first()
        .context("missing instrumented binary for llvm-cov export")?;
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
    ensure!(
        export_out.status.success(),
        "llvm-cov export failed for {}: {}",
        abs_file.display(),
        diagnostic(&export_out)
    );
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
    spans: &[(usize, usize)],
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
        for ((&(start_line, end_line), &flag), union) in
            spans.iter().zip(matched.iter()).zip(unions.iter_mut())
        {
            if flag && ls >= start_line && le <= end_line {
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
    spans: &[(usize, usize)],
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
                for ((&(start_line, end_line), flag), union) in
                    spans.iter().zip(matched.iter_mut()).zip(unions.iter_mut())
                {
                    if ls >= start_line && le <= end_line {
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
    spans: &[(usize, usize)],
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
                for (&(start_line, end_line), line_counts) in spans.iter().zip(maps.iter_mut()) {
                    if line >= start_line && line <= end_line {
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

/// Compute source-level-union metrics for every `(start_line, end_line)` span in `abs_file` in one pass.
#[expect(
    clippy::redundant_pub_crate,
    reason = "exposed within the crate for unit and property verification"
)]
pub(crate) fn measure_spans(
    export: &Value,
    abs_file: &Path,
    spans: &[(usize, usize)],
) -> Vec<Metrics> {
    if spans.is_empty() {
        return Vec::new();
    }
    let target_name = abs_file.to_string_lossy();
    let Some(data) = export
        .get("data")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
    else {
        return vec![
            Metrics {
                functions_total: 1,
                functions_missed: 1,
                ..Metrics::default()
            };
            spans.len()
        ];
    };

    let unions = collect_function_unions(data, target_name.as_ref(), spans);
    let line_maps = collect_line_counts(data, target_name.as_ref(), spans);

    unions
        .into_iter()
        .zip(line_maps)
        .map(|(union, line_counts)| {
            let (functions_total, functions_missed) = if union.matched_functions == 0 {
                (1, 1)
            } else {
                (1, usize::from(union.function_hits == 0))
            };
            let regions_total = union.regions.len();
            let regions_missed = union.regions.values().filter(|&&count| count == 0).count();
            let lines_total = line_counts.len();
            let lines_missed = line_counts.values().filter(|&&count| count == 0).count();
            #[expect(
                clippy::disallowed_methods,
                reason = "branch counts saturate at usize::MAX"
            )]
            let branches_total = union.branches.len().saturating_add(union.branches.len());
            #[expect(
                clippy::disallowed_methods,
                reason = "branch miss counts saturate at usize::MAX"
            )]
            let branches_missed = union
                .branches
                .values()
                .map(|&(t_count, f_count)| {
                    usize::from(t_count == 0).saturating_add(usize::from(f_count == 0))
                })
                .sum();

            Metrics {
                branches_missed,
                branches_total,
                functions_missed,
                functions_total,
                lines_missed,
                lines_total,
                regions_missed,
                regions_total,
            }
        })
        .collect()
}

/// Cached per-span metrics for one public client's isolated unit, property, and combined runs.
struct ClientMetrics {
    /// Combined unit+property metrics indexed by file span slot (if any test ran).
    combined: Option<Vec<Metrics>>,
    /// Property suite metrics indexed by file span slot and executed test names.
    property: (Vec<String>, Option<Vec<Metrics>>),
    /// Unit suite metrics indexed by file span slot and executed test names.
    unit: (Vec<String>, Option<Vec<Metrics>>),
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
type ClientKey = (String, TargetKind, String, PathBuf, String, String);

/// Resolve which binary and test names own one suite (`tests` or `proptests`) for a client.
fn resolve_suite_binary<'bin>(
    production: &'bin InstrumentedBinary,
    external: Option<&'bin InstrumentedBinary>,
    prefix: &str,
    suite_segment: &str,
) -> (&'bin InstrumentedBinary, Vec<String>) {
    let inline_tests = matching_tests(&production.tests, &[prefix.to_owned()]);
    if !inline_tests.is_empty() {
        return (production, inline_tests);
    }
    if let Some(ext_binary) = external {
        let prefixes = external_suite_prefixes(&[prefix.to_owned()], suite_segment);
        let ext_tests = matching_tests(&ext_binary.tests, &prefixes);
        if !ext_tests.is_empty() {
            return (ext_binary, ext_tests);
        }
    }
    (production, Vec::new())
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
    id: usize,
    abs_file: &Path,
    spans: &[(usize, usize)],
    unit_prefix: &str,
    prop_prefix: &str,
) -> Result<ClientMetrics> {
    let (unit_binary, unit_tests) =
        resolve_suite_binary(binary, external_unit, unit_prefix, "tests");
    let (prop_binary, prop_tests) =
        resolve_suite_binary(binary, external_property, prop_prefix, "proptests");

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
        Some(measure_spans(&export, abs_file, spans))
    };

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
        unit: (unit_tests, unit_metrics),
    })
}

/// Deduplicated span table per absolute source file and each item's slot index.
struct FileSpanIndex {
    /// Per-file list of unique `(start_line, end_line)` spans.
    by_file: BTreeMap<PathBuf, Vec<(usize, usize)>>,
    /// For each `TargetItem` index, its slot inside `by_file[&abs_file]`.
    item_slots: Vec<usize>,
}

/// Index unique line spans per absolute source file for every selected `TargetItem`.
fn index_file_spans(root: &Path, items: &[TargetItem<'_>]) -> FileSpanIndex {
    let mut by_file: BTreeMap<PathBuf, Vec<(usize, usize)>> = BTreeMap::new();
    let mut slot_lookup: BTreeMap<(PathBuf, (usize, usize)), usize> = BTreeMap::new();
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
    /// Optional external `[[test]]` target name for property tests.
    external_property: Option<String>,
    /// Optional external `[[test]]` target name for unit tests.
    external_unit: Option<String>,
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
) -> Vec<ClientJob> {
    let mut seen = BTreeSet::new();
    let mut jobs: Vec<ClientJob> = Vec::new();
    for (item, &slot) in items.iter().zip(span_index.item_slots.iter()) {
        let abs_file = root.join(item.file);
        if item.public {
            let key = (
                item.package.to_owned(),
                item.target_kind,
                item.target_name.to_owned(),
                abs_file,
                item.unit_prefixes.first().cloned().unwrap_or_default(),
                item.property_prefixes.first().cloned().unwrap_or_default(),
            );
            if seen.insert(key.clone()) {
                jobs.push(ClientJob {
                    external_property: item.external_property_target.map(str::to_owned),
                    external_unit: item.external_unit_target.map(str::to_owned),
                    key,
                    public_slot: Some(slot),
                });
            }
        } else {
            for (unit_prefix, prop_prefix) in
                item.unit_prefixes.iter().zip(item.property_prefixes.iter())
            {
                let key = (
                    item.package.to_owned(),
                    item.target_kind,
                    item.target_name.to_owned(),
                    abs_file.clone(),
                    unit_prefix.clone(),
                    prop_prefix.clone(),
                );
                if seen.insert(key.clone()) {
                    jobs.push(ClientJob {
                        external_property: item.external_property_target.map(str::to_owned),
                        external_unit: item.external_unit_target.map(str::to_owned),
                        key,
                        public_slot: None,
                    });
                }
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
    binaries: &BTreeMap<(&str, BinarySpec<'_>), InstrumentedBinary>,
    span_index: &FileSpanIndex,
    items: &[TargetItem<'_>],
    max_workers: Option<NonZeroUsize>,
    fail_fast: bool,
) -> Result<BTreeMap<ClientKey, ClientMetrics>> {
    let jobs = collect_client_jobs(root, span_index, items);
    let workers = max_workers
        .map_or_else(
            || thread::available_parallelism().map_or(1, NonZeroUsize::get),
            NonZeroUsize::get,
        )
        .min(jobs.len().max(1));
    let cursor = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let results: Result<Vec<Vec<(ClientKey, ClientMetrics)>>> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            handles.push(scope.spawn(|| -> Result<Vec<(ClientKey, ClientMetrics)>> {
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
                    let bin_key = (
                        key.0.as_str(),
                        BinarySpec::Production(key.1, key.2.as_str()),
                    );
                    let binary = binaries
                        .get(&bin_key)
                        .context("missing instrumented binary for coverage client")?;
                    let external_unit = job.external_unit.as_deref().and_then(|name| {
                        binaries.get(&(key.0.as_str(), BinarySpec::ExternalTest(name)))
                    });
                    let external_property = job.external_property.as_deref().and_then(|name| {
                        binaries.get(&(key.0.as_str(), BinarySpec::ExternalTest(name)))
                    });
                    let spans = span_index
                        .by_file
                        .get(&key.3)
                        .map_or(&[][..], Vec::as_slice);
                    let metrics = measure_client(
                        cov_work,
                        tools,
                        binary,
                        external_unit,
                        external_property,
                        index,
                        &key.3,
                        spans,
                        &key.4,
                        &key.5,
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
            }));
        }
        let mut batches = Vec::with_capacity(workers);
        for handle in handles {
            let batch = handle
                .join()
                .map_err(|panic| anyhow::anyhow!("coverage worker panicked: {panic:?}"))??;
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

/// Format one suite's span metrics as JSON.
fn suite_json(tests: &[String], metrics: Option<Metrics>) -> (bool, Value) {
    let Some(measured) = metrics else {
        return (
            false,
            json!({
                "covered": false,
                "tests_run": [],
                "reason": "no matching tests found",
            }),
        );
    };
    let covered = measured.is_complete();
    (
        covered,
        json!({
            "covered": covered,
            "tests_run": tests,
            "metrics": measured.to_json(),
        }),
    )
}

/// Measure standalone unit, property, and combined coverage for one public function.
fn measure_public_item(
    root: &Path,
    item: &TargetItem<'_>,
    slot: usize,
    cache: &BTreeMap<ClientKey, ClientMetrics>,
) -> Result<(bool, Value)> {
    let lines = span_lines(item.source, item.span);
    let abs_file = root.join(item.file);
    let unit_prefix = item.unit_prefixes.first().map_or("", String::as_str);
    let prop_prefix = item.property_prefixes.first().map_or("", String::as_str);
    let key = (
        item.package.to_owned(),
        item.target_kind,
        item.target_name.to_owned(),
        abs_file,
        unit_prefix.to_owned(),
        prop_prefix.to_owned(),
    );
    let client = cache
        .get(&key)
        .context("missing cached public client coverage metrics")?;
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
    let (unit_ok, unit_json) = suite_json(&client.unit.0, unit_metric);
    let (prop_ok, prop_json) = suite_json(&client.property.0, prop_metric);
    let (combined_ok, combined_json) = combined_metric.map_or_else(
        || {
            (
                false,
                json!({
                    "covered": false,
                    "reason": "no matching unit or property tests found",
                }),
            )
        },
        |measured| {
            let covered = measured.is_complete();
            (
                covered,
                json!({
                    "covered": covered,
                    "metrics": measured.to_json(),
                }),
            )
        },
    );
    let passed = unit_ok && prop_ok;
    let row = json!({
        "file": item.file,
        "function": item.identity,
        "visibility": "public",
        "package": item.package,
        "target": item.target_name,
        "span_lines": [lines.0, lines.1],
        "passed": passed,
        "combined_passed": combined_ok,
        "unit": unit_json,
        "property": prop_json,
        "combined": combined_json,
    });
    Ok((passed, row))
}

/// Measure coverage of a private helper strictly through each public client method in its module.
fn measure_private_item(
    root: &Path,
    item: &TargetItem<'_>,
    slot: usize,
    cache: &BTreeMap<ClientKey, ClientMetrics>,
) -> Result<(bool, Value)> {
    let lines = span_lines(item.source, item.span);
    let abs_file = root.join(item.file);
    let mut covering_clients = Vec::new();
    let mut unit_clients = Vec::new();
    let mut property_clients = Vec::new();
    let mut combined_clients = Vec::new();

    for (unit_prefix, prop_prefix) in item.unit_prefixes.iter().zip(item.property_prefixes.iter()) {
        let key = (
            item.package.to_owned(),
            item.target_kind,
            item.target_name.to_owned(),
            abs_file.clone(),
            unit_prefix.clone(),
            prop_prefix.clone(),
        );
        let client = cache
            .get(&key)
            .context("missing cached private client coverage metrics")?;
        let unit_ok = client
            .unit
            .1
            .as_ref()
            .and_then(|rows| rows.get(slot))
            .is_some_and(|measured| measured.is_complete());
        let prop_ok = client
            .property
            .1
            .as_ref()
            .and_then(|rows| rows.get(slot))
            .is_some_and(|measured| measured.is_complete());
        let combined_ok = client
            .combined
            .as_ref()
            .and_then(|rows| rows.get(slot))
            .is_some_and(|measured| measured.is_complete());
        if unit_ok {
            unit_clients.push(unit_prefix.clone());
        }
        if prop_ok {
            property_clients.push(prop_prefix.clone());
        }
        if unit_ok && prop_ok {
            covering_clients.push(unit_prefix.clone());
        }
        if combined_ok {
            combined_clients.push(unit_prefix.clone());
        }
    }

    let passed = !covering_clients.is_empty();
    let combined_passed = !combined_clients.is_empty();
    let row = json!({
        "file": item.file,
        "function": item.identity,
        "visibility": "private",
        "package": item.package,
        "target": item.target_name,
        "span_lines": [lines.0, lines.1],
        "passed": passed,
        "combined_passed": combined_passed,
        "covering_clients": covering_clients,
        "unit_clients": unit_clients,
        "property_clients": property_clients,
        "combined_clients": combined_clients,
    });
    Ok((passed, row))
}

/// Run isolated unit and property coverage across every selected production owner.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling driver module"
)]
pub(crate) fn run(
    checkout: &Checkout,
    cargo_target: &Path,
    items: &[TargetItem<'_>],
    jobs: Option<NonZeroUsize>,
    fail_fast: bool,
    journal: &Journal,
) -> Result<Summary> {
    let root = checkout.root();
    let tools = resolve_llvm_tools(root)?;
    let cov_target = cargo_target.join("rti/coverage-target");
    fs::create_dir_all(&cov_target)?;
    let cov_work = tempfile::tempdir()?;

    let mut binaries: BTreeMap<(&str, BinarySpec<'_>), InstrumentedBinary> = BTreeMap::new();
    for item in items {
        let prod_key = (
            item.package,
            BinarySpec::Production(item.target_kind, item.target_name),
        );
        if let Entry::Vacant(entry) = binaries.entry(prod_key) {
            let built =
                build_instrumented(checkout, &cov_target, &tools, item.package, prod_key.1)?;
            entry.insert(built);
        }
        for ext_name in [item.external_unit_target, item.external_property_target]
            .into_iter()
            .flatten()
        {
            let ext_key = (item.package, BinarySpec::ExternalTest(ext_name));
            if let Entry::Vacant(entry) = binaries.entry(ext_key) {
                let built =
                    build_instrumented(checkout, &cov_target, &tools, item.package, ext_key.1)?;
                entry.insert(built);
            }
        }
    }

    let span_index = index_file_spans(root, items);
    let cache = populate_client_cache(
        root,
        cov_work.path(),
        &tools,
        &binaries,
        &span_index,
        items,
        jobs,
        fail_fast,
    )?;
    let mut rows = Vec::with_capacity(items.len());
    let mut all_passed = true;

    for (item, &slot) in items.iter().zip(span_index.item_slots.iter()) {
        if !item.public {
            continue;
        }
        let key = (
            item.package.to_owned(),
            item.target_kind,
            item.target_name.to_owned(),
            root.join(item.file),
            item.unit_prefixes.first().cloned().unwrap_or_default(),
            item.property_prefixes.first().cloned().unwrap_or_default(),
        );
        if fail_fast && !cache.contains_key(&key) {
            continue;
        }
        let (passed, row) = measure_public_item(root, item, slot, &cache)?;
        all_passed &= passed;
        journal.record("coverage_measured", None, &row)?;
        rows.push(row);
        if fail_fast && !passed {
            return Ok(Summary { all_passed, rows });
        }
    }

    for (item, &slot) in items.iter().zip(span_index.item_slots.iter()) {
        if !item.public {
            let (passed, row) = measure_private_item(root, item, slot, &cache)?;
            all_passed &= passed;
            journal.record("coverage_measured", None, &row)?;
            rows.push(row);
            if fail_fast && !passed {
                return Ok(Summary { all_passed, rows });
            }
        }
    }

    Ok(Summary { all_passed, rows })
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
    use crate::workspace::TargetKind;
    use crate::{FunctionSpan, Journal};
    use serde_json::{Value, json};
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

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

        let unit_prefixes = vec!["tests::covered::".to_owned()];
        let prop_prefixes = vec!["proptests::covered::".to_owned()];
        let missing_unit = vec!["tests::uncovered::".to_owned()];
        let missing_prop = vec!["proptests::uncovered::".to_owned()];

        let items = vec![
            TargetItem {
                external_property_target: None,
                external_unit_target: None,
                file: Path::new("src/lib.rs"),
                identity: "covered",
                package: "cov_fixture",
                property_prefixes: &prop_prefixes,
                public: true,
                source: &source,
                span: FunctionSpan::new(covered_start, covered_end).unwrap(),
                target_kind: TargetKind::Lib,
                target_name: "cov_fixture",
                unit_prefixes: &unit_prefixes,
            },
            TargetItem {
                external_property_target: None,
                external_unit_target: None,
                file: Path::new("src/lib.rs"),
                identity: "uncovered",
                package: "cov_fixture",
                property_prefixes: &missing_prop,
                public: true,
                source: &source,
                span: FunctionSpan::new(uncovered_start, uncovered_end).unwrap(),
                target_kind: TargetKind::Lib,
                target_name: "cov_fixture",
                unit_prefixes: &missing_unit,
            },
            TargetItem {
                external_property_target: None,
                external_unit_target: None,
                file: Path::new("src/lib.rs"),
                identity: "helper",
                package: "cov_fixture",
                property_prefixes: &prop_prefixes,
                public: false,
                source: &source,
                span: FunctionSpan::new(helper_start, helper_end).unwrap(),
                target_kind: TargetKind::Lib,
                target_name: "cov_fixture",
                unit_prefixes: &unit_prefixes,
            },
        ];

        let run_dir = root.join("target/rti/run-test");
        fs::create_dir_all(&run_dir).expect("run dir");
        let journal = Journal::create(&run_dir, &"0".repeat(40)).expect("journal");
        let summary = run(
            &checkout,
            &root.join("target"),
            &items,
            None,
            false,
            &journal,
        )
        .expect("coverage run");

        assert!(!summary.all_passed);
        assert_eq!(summary.rows.len(), 3);
        assert_eq!(summary.rows[0]["function"], "covered");
        assert_eq!(summary.rows[0]["passed"], true);
        assert_eq!(summary.rows[1]["function"], "uncovered");
        assert_eq!(summary.rows[1]["passed"], false);
        assert_eq!(summary.rows[2]["function"], "helper");
        assert_eq!(summary.rows[2]["passed"], true);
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
        let unit_prefixes = vec!["ops::tests::clamp_pos::".to_owned()];
        let prop_prefixes = vec!["ops::proptests::clamp_pos::".to_owned()];
        let items = vec![TargetItem {
            external_property_target: Some("property"),
            external_unit_target: Some("unit"),
            file: Path::new("src/ops.rs"),
            identity: "ops::clamp_pos",
            package: "ext_cov",
            property_prefixes: &prop_prefixes,
            public: true,
            source: ops_source,
            span: FunctionSpan::new(0, ops_source.len()).unwrap(),
            target_kind: TargetKind::Lib,
            target_name: "ext_cov",
            unit_prefixes: &unit_prefixes,
        }];

        let run_dir = root.join("target/rti/run-ext");
        fs::create_dir_all(&run_dir).expect("run dir");
        let journal = Journal::create(&run_dir, &"0".repeat(40)).expect("journal");
        let summary = run(
            &checkout,
            &root.join("target"),
            &items,
            None,
            false,
            &journal,
        )
        .expect("external coverage run");

        assert!(summary.all_passed, "{summary:?}");
        assert_eq!(summary.rows.len(), 1);
        assert_eq!(summary.rows[0]["passed"], true);
        assert_eq!(summary.rows[0]["combined_passed"], true);
        assert_eq!(summary.rows[0]["unit"]["covered"], true);
        assert_eq!(summary.rows[0]["property"]["covered"], true);
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for isolated coverage calculation and execution.

    mod metrics {
        //! Unit tests for `Metrics` completeness and JSON serialization.
        use super::super::Metrics;
        use serde_json::json;

        mod is_complete {
            use super::Metrics;

            #[test]
            fn complete_iff_all_missed_counts_are_zero() {
                let clean = Metrics {
                    branches_missed: 0,
                    branches_total: 4,
                    functions_missed: 0,
                    functions_total: 1,
                    lines_missed: 0,
                    lines_total: 3,
                    regions_missed: 0,
                    regions_total: 5,
                };
                assert!(clean.is_complete());
                assert!(
                    !Metrics {
                        functions_missed: 1,
                        ..clean
                    }
                    .is_complete()
                );
                assert!(
                    !Metrics {
                        lines_missed: 1,
                        ..clean
                    }
                    .is_complete()
                );
                assert!(
                    !Metrics {
                        regions_missed: 1,
                        ..clean
                    }
                    .is_complete()
                );
                assert!(
                    !Metrics {
                        branches_missed: 1,
                        ..clean
                    }
                    .is_complete()
                );
            }
        }

        mod to_json {
            use super::{Metrics, json};

            #[test]
            fn renders_all_four_axes() {
                let metrics = Metrics {
                    branches_missed: 1,
                    branches_total: 2,
                    functions_missed: 0,
                    functions_total: 1,
                    lines_missed: 2,
                    lines_total: 4,
                    regions_missed: 3,
                    regions_total: 6,
                };
                let one: usize = 1;
                let zero: usize = 0;
                let four: usize = 4;
                let two: usize = 2;
                let six: usize = 6;
                let three: usize = 3;
                assert_eq!(
                    metrics.to_json(),
                    json!({
                        "functions": {"total": one, "missed": zero},
                        "lines": {"total": four, "missed": two},
                        "regions": {"total": six, "missed": three},
                        "branches": {"total": two, "missed": one},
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

    mod matching_tests {
        use super::super::{BTreeSet, matching_tests};

        #[test]
        fn selects_direct_leaf_children_and_normalizes_raw_identifiers() {
            let all: BTreeSet<String> = [
                "m::tests::r#type::leaf_a",
                "m::tests::r#type::nested::deep",
                "m::tests::other::leaf_b",
                "m::tests::type::",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            let prefixes = vec!["m::tests::type::".to_owned()];
            assert_eq!(
                matching_tests(&all, &prefixes),
                vec!["m::tests::r#type::leaf_a".to_owned()]
            );
        }
    }

    mod span_lines {
        #![expect(clippy::expect_used, reason = "fixed test spans are valid")]
        use super::super::span_lines;
        use crate::FunctionSpan;

        #[test]
        fn computes_inclusive_one_based_line_numbers() {
            let src = "line1\nline2\nline3\n";
            let span = FunctionSpan::new(6, 17).expect("span");
            assert_eq!(span_lines(src, span), (2, 3));
            let single = FunctionSpan::new(0, 1).expect("single");
            assert_eq!(span_lines(src, single), (1, 1));
        }
    }

    mod measure_spans {
        #![expect(
            clippy::indexing_slicing,
            reason = "test assertions verify exact output length before indexing"
        )]
        use super::super::test_support::sample_export;
        use super::super::{Metrics, measure_spans};
        use serde_json::json;
        use std::path::Path;

        #[test]
        fn measures_multiple_spans_and_handles_missing_sections() {
            assert_eq!(
                measure_spans(&json!({}), Path::new("/a.rs"), &[]),
                Vec::new()
            );
            let missing_data = measure_spans(&json!({}), Path::new("/a.rs"), &[(1, 3)]);
            assert_eq!(missing_data.len(), 1);
            assert!(!missing_data[0].is_complete());

            let no_arrays = measure_spans(&json!({"data": [{}]}), Path::new("/a.rs"), &[(1, 3)]);
            assert_eq!(no_arrays[0].functions_missed, 1);

            let export = sample_export("/a.rs", 2, 2, 1, 1, 2);
            let measured =
                measure_spans(&export, Path::new("/a.rs"), &[(2, 4), (20, 22), (30, 35)]);
            assert_eq!(measured.len(), 3);
            assert_eq!(
                measured[0],
                Metrics {
                    branches_missed: 0,
                    branches_total: 2,
                    functions_missed: 0,
                    functions_total: 1,
                    lines_missed: 0,
                    lines_total: 2,
                    regions_missed: 0,
                    regions_total: 1,
                }
            );
            assert!(measured[0].is_complete());
            assert_eq!(measured[1].functions_missed, 0);
            assert_eq!(measured[2].functions_missed, 1);

            let missed = sample_export("/a.rs", 0, 0, 1, 0, 0);
            let measured_missed = measure_spans(&missed, Path::new("/a.rs"), &[(2, 4)]);
            assert_eq!(measured_missed[0].functions_missed, 1);
            assert_eq!(measured_missed[0].regions_missed, 1);
            assert_eq!(measured_missed[0].branches_missed, 1);
            assert_eq!(measured_missed[0].lines_missed, 1);
        }
    }

    mod run {
        use super::super::test_support::{check_end_to_end, check_external_blackbox_targets};

        #[test]
        fn measures_public_private_and_uncovered_functions() {
            check_end_to_end(7);
        }

        #[test]
        fn measures_external_blackbox_unit_and_property_test_targets() {
            check_external_blackbox_targets();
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

    mod metrics {
        //! Property tests for `Metrics`.
        use super::super::Metrics;
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        mod is_complete {
            #![expect(
                clippy::disallowed_methods,
                reason = "synthetic totals stay bounded above missed counts"
            )]
            use super::{Config, Metrics, proptest};

            proptest! {
                #![proptest_config(Config::with_cases(64))]
                #[test]
                fn matches_zero_miss_conjunction(
                    fm in 0usize..3,
                    lm in 0usize..3,
                    rm in 0usize..3,
                    bm in 0usize..3,
                ) {
                    let metrics = Metrics {
                        branches_missed: bm,
                        branches_total: bm.saturating_add(2),
                        functions_missed: fm,
                        functions_total: 1,
                        lines_missed: lm,
                        lines_total: lm.saturating_add(2),
                        regions_missed: rm,
                        regions_total: rm.saturating_add(2),
                    };
                    assert_eq!(metrics.is_complete(), fm == 0 && lm == 0 && rm == 0 && bm == 0);
                }
            }
        }

        mod to_json {
            #![expect(
                clippy::indexing_slicing,
                reason = "JSON object keys are verified against emitted schema"
            )]
            use super::{Config, Metrics, proptest};

            proptest! {
                #![proptest_config(Config::with_cases(64))]
                #[test]
                fn preserves_all_counts(
                    ft in 0usize..10,
                    fm in 0usize..10,
                    lt in 0usize..10,
                    lm in 0usize..10,
                    rt in 0usize..10,
                    rm in 0usize..10,
                    bt in 0usize..10,
                    bm in 0usize..10,
                ) {
                    let metrics = Metrics {
                        branches_missed: bm,
                        branches_total: bt,
                        functions_missed: fm,
                        functions_total: ft,
                        lines_missed: lm,
                        lines_total: lt,
                        regions_missed: rm,
                        regions_total: rt,
                    };
                    let value = metrics.to_json();
                    assert_eq!(value["functions"]["total"], ft);
                    assert_eq!(value["functions"]["missed"], fm);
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

    mod matching_tests {
        use super::super::{BTreeSet, matching_tests};
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        proptest! {
            #![proptest_config(Config::with_cases(64))]
            #[test]
            fn selects_only_single_leaf_descendants(
                module in "[a-z]{1,6}",
                leaf in "[a-z]{1,6}",
                other in "[a-z]{1,6}",
                raw in any::<bool>(),
            ) {
                let seg = if raw { format!("r#{module}") } else { module.clone() };
                let direct = format!("tests::{seg}::{leaf}");
                let nested = format!("tests::{seg}::sub::{leaf}");
                let sibling = format!("tests::other_{other}::{leaf}");
                let empty_leaf = format!("tests::{seg}::");
                let all: BTreeSet<String> = [direct.clone(), nested, sibling, empty_leaf]
                    .into_iter()
                    .collect();
                let prefixes = vec![format!("tests::{module}::")];
                assert_eq!(matching_tests(&all, &prefixes), vec![direct]);
            }
        }
    }

    mod span_lines {
        #![expect(
            clippy::expect_used,
            reason = "non-empty lines yield a valid byte span"
        )]
        use super::super::span_lines;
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
                let (start, end) = span_lines(&source, span);
                assert_eq!(start, 1);
                assert_eq!(end, lines.len());
            }
        }
    }

    mod measure_spans {
        #![expect(
            clippy::indexing_slicing,
            reason = "test asserts single-element output before indexing"
        )]
        use super::super::measure_spans;
        use super::super::test_support::sample_export;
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
                assert_eq!(measure_spans(&json!({}), Path::new("/p.rs"), &[]), Vec::new());
                let missing = measure_spans(&json!({}), Path::new("/p.rs"), &[(1, 2)]);
                assert_eq!(missing.len(), 1);
                assert!(!missing[0].is_complete());
                let export = sample_export("/p.rs", fn_c, reg_c, t_c, f_c, line_c);
                let out = measure_spans(&export, Path::new("/p.rs"), &[(2, 4), (30, 35)]);
                assert_eq!(out.len(), 2);
                let expected = fn_c > 0 && reg_c > 0 && t_c > 0 && f_c > 0 && line_c > 0;
                assert_eq!(out[0].is_complete(), expected);
                assert!(!out[1].is_complete());
            }
        }
    }

    mod run {
        use super::super::test_support::check_end_to_end;
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        proptest! {
            #![proptest_config(Config::with_cases(1))]
            #[test]
            fn verifies_generated_branch_witness(value in 1i32..100i32) {
                check_end_to_end(value);
            }
        }
    }
}
