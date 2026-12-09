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
use crate::workspace::TargetKind;
use crate::{FunctionSpan, Journal};
use alloc::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use anyhow::{Context as _, Result, ensure};
use core::num::NonZeroUsize;
use core::sync::atomic::{AtomicUsize, Ordering};
use serde_json::{Value, json};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;

/// Default nightly toolchain providing LLVM branch coverage instrumentation.
const DEFAULT_COVERAGE_TOOLCHAIN: &str = "nightly-2026-09-03";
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
#[derive(Clone, Copy, Debug, Default)]
struct Metrics {
    /// Branch edges missed (`true` or `false` count equal to zero).
    branches_missed: usize,
    /// Total branch edges (2 per branch region).
    branches_total: usize,
    /// Monomorphized function groups missed.
    functions_missed: usize,
    /// Monomorphized function groups observed in span (at least 1).
    functions_total: usize,
    /// Executable lines missed.
    lines_missed: usize,
    /// Executable lines observed in span.
    lines_total: usize,
    /// Code regions missed.
    regions_missed: usize,
    /// Code regions observed in span.
    regions_total: usize,
}

impl Metrics {
    /// Whether every measured axis has zero misses.
    const fn is_complete(self) -> bool {
        self.functions_missed == 0
            && self.lines_missed == 0
            && self.regions_missed == 0
            && self.branches_missed == 0
    }

    /// Render the four coverage axes as JSON.
    fn to_json(self) -> Value {
        json!({
            "functions": {"total": self.functions_total, "missed": self.functions_missed},
            "lines": {"total": self.lines_total, "missed": self.lines_missed},
            "regions": {"total": self.regions_total, "missed": self.regions_missed},
            "branches": {"total": self.branches_total, "missed": self.branches_missed},
        })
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

/// Compile one Cargo test target with LLVM source-based branch coverage enabled.
fn build_instrumented(
    checkout: &Checkout,
    cov_target: &Path,
    tools: &LlvmTools,
    package: &str,
    target_kind: TargetKind,
    target_name: &str,
) -> Result<InstrumentedBinary> {
    let root = checkout.root();
    let mut command = Command::new("cargo");
    command
        .current_dir(root)
        .env("RUSTUP_TOOLCHAIN", &tools.toolchain)
        .env("CARGO_TARGET_DIR", cov_target)
        .env("LLVM_PROFILE_FILE", "/dev/null")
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
    match target_kind {
        TargetKind::Bin => {
            command.args(["--bin", target_name]);
        }
        TargetKind::Cdylib
        | TargetKind::Dylib
        | TargetKind::Lib
        | TargetKind::ProcMacro
        | TargetKind::Rlib
        | TargetKind::Staticlib => {
            command.arg("--lib");
        }
    }
    let output = checkout
        .run(&mut command, &[])
        .map_err(anyhow::Error::msg)?;
    ensure!(
        output.status.success(),
        "instrumented build failed for {package}/{target_name}: {}",
        diagnostic(&output)
    );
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
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == target_kind.as_str()))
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
fn strip_raw_segments(path: &str) -> String {
    path.split("::")
        .map(|segment| segment.strip_prefix("r#").unwrap_or(segment))
        .collect::<Vec<_>>()
        .join("::")
}

/// Select exact single-leaf test names matching any prefix.
fn matching_tests(all: &BTreeSet<String>, prefixes: &[String]) -> Vec<String> {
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
fn span_lines(source: &str, span: FunctionSpan) -> (usize, usize) {
    let range = span.range();
    let start_prefix = source.get(..range.start).unwrap_or_default();
    let end_offset = range
        .end
        .checked_sub(1)
        .map_or(range.start, |prev| prev.max(range.start));
    let end_prefix = source.get(..end_offset).unwrap_or_default();
    let start_line = add_usize(start_prefix.matches('\n').count(), 1);
    let end_line = add_usize(end_prefix.matches('\n').count(), 1);
    (start_line, end_line)
}

/// Run exact test names against an instrumented binary and write a `.profraw` file.
fn run_suite_profile(binary: &InstrumentedBinary, tests: &[String], profraw: &Path) -> Result<()> {
    let output = Command::new(&binary.path)
        .current_dir(&binary.package_dir)
        .env(DYNAMIC_LIBRARY_PATH, &binary.library_path)
        .env("LLVM_PROFILE_FILE", profraw)
        .args(["--exact", "--test-threads=1"])
        .args(tests)
        .output()?;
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
    binary: &Path,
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
    let export_out = Command::new(&tools.cov)
        .args(["export", "--format=text", "--instr-profile"])
        .arg(profdata)
        .arg(binary)
        .arg(abs_file)
        .output()?;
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

/// Add two `u64` counts with saturation at `u64::MAX`.
const fn add_u64(lhs: u64, rhs: u64) -> u64 {
    match lhs.checked_add(rhs) {
        Some(sum) => sum,
        None => u64::MAX,
    }
}

/// Add two `usize` counts with saturation at `usize::MAX`.
const fn add_usize(lhs: usize, rhs: usize) -> usize {
    match lhs.checked_add(rhs) {
        Some(sum) => sum,
        None => usize::MAX,
    }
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

/// Accumulate function, region, and branch counts from LLVM JSON `functions` entries.
fn collect_function_union(
    data: &Value,
    target_name: &str,
    start_line: usize,
    end_line: usize,
) -> FunctionUnion {
    let mut union = FunctionUnion::default();
    let Some(functions) = data.get("functions").and_then(Value::as_array) else {
        return union;
    };
    for func in functions {
        let filenames: Vec<&str> = func
            .get("filenames")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut in_target_span = false;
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
                if filenames.get(fid).copied() == Some(target_name)
                    && ls >= start_line
                    && le <= end_line
                {
                    in_target_span = true;
                    if kind == 0 {
                        let entry = union.regions.entry((ls, cs, le, ce)).or_insert(0);
                        *entry = add_u64(*entry, count);
                    }
                }
            }
        }
        if !in_target_span {
            continue;
        }
        union.matched_functions = add_usize(union.matched_functions, 1);
        let count = func.get("count").and_then(Value::as_u64).unwrap_or(0);
        union.function_hits = add_u64(union.function_hits, count);
        if let Some(func_branches) = func.get("branches").and_then(Value::as_array) {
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
                if kind == 4
                    && filenames.get(fid).copied() == Some(target_name)
                    && ls >= start_line
                    && le <= end_line
                {
                    let entry = union.branches.entry((ls, cs, le, ce)).or_insert((0, 0));
                    entry.0 = add_u64(entry.0, t_count);
                    entry.1 = add_u64(entry.1, f_count);
                }
            }
        }
    }
    union
}

/// Collect maximum per-line execution counts from LLVM file `segments` inside `start_line..=end_line`.
fn collect_line_counts(
    data: &Value,
    target_name: &str,
    start_line: usize,
    end_line: usize,
) -> BTreeMap<usize, u64> {
    let mut line_counts: BTreeMap<usize, u64> = BTreeMap::new();
    let Some(files) = data.get("files").and_then(Value::as_array) else {
        return line_counts;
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
                if has_count && !is_gap && line >= start_line && line <= end_line {
                    let entry = line_counts.entry(line).or_insert(0);
                    if count > *entry {
                        *entry = count;
                    }
                }
            }
        }
    }
    line_counts
}

/// Compute source-level-union metrics inside `(start_line..=end_line)` for `abs_file`.
fn measure_span(export: &Value, abs_file: &Path, start_line: usize, end_line: usize) -> Metrics {
    let target_name = abs_file.to_string_lossy();
    let Some(data) = export
        .get("data")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
    else {
        return Metrics {
            functions_total: 1,
            functions_missed: 1,
            ..Metrics::default()
        };
    };

    let union = collect_function_union(data, target_name.as_ref(), start_line, end_line);
    let line_counts = collect_line_counts(data, target_name.as_ref(), start_line, end_line);

    let (functions_total, functions_missed) = if union.matched_functions == 0 {
        (1, 1)
    } else {
        (1, usize::from(union.function_hits == 0))
    };
    let regions_total = union.regions.len();
    let regions_missed = union.regions.values().filter(|&&count| count == 0).count();
    let lines_total = line_counts.len();
    let lines_missed = line_counts.values().filter(|&&count| count == 0).count();
    let branches_total = add_usize(union.branches.len(), union.branches.len());
    let branches_missed = union
        .branches
        .values()
        .map(|&(t_count, f_count)| add_usize(usize::from(t_count == 0), usize::from(f_count == 0)))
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
}

/// Cached LLVM export JSON for one public client's isolated unit, property, and combined runs.
struct ClientExports {
    /// Combined unit+property LLVM export JSON (if any test ran).
    combined: Option<Value>,
    /// Property suite LLVM export JSON and executed test names.
    property: (Vec<String>, Option<Value>),
    /// Unit suite LLVM export JSON and executed test names.
    unit: (Vec<String>, Option<Value>),
}

/// Cache key identifying one public client's test prefixes within one file and target.
type ClientKey = (String, TargetKind, String, PathBuf, String, String);

/// Measure unit, property, and combined LLVM exports for one public client prefix pair.
fn measure_client_exports(
    cov_work: &Path,
    tools: &LlvmTools,
    binary: &InstrumentedBinary,
    id: usize,
    abs_file: &Path,
    unit_prefix: &str,
    prop_prefix: &str,
) -> Result<ClientExports> {
    let unit_tests = matching_tests(&binary.tests, &[unit_prefix.to_owned()]);
    let prop_tests = matching_tests(&binary.tests, &[prop_prefix.to_owned()]);

    let unit_raw = cov_work.join(format!("client-{id}.unit.profraw"));
    let unit_data = cov_work.join(format!("client-{id}.unit.profdata"));
    let unit_export = if unit_tests.is_empty() {
        None
    } else {
        run_suite_profile(binary, &unit_tests, &unit_raw)?;
        Some(export_profile_json(
            tools,
            &[unit_raw.as_path()],
            &unit_data,
            &binary.path,
            abs_file,
        )?)
    };

    let prop_raw = cov_work.join(format!("client-{id}.property.profraw"));
    let prop_data = cov_work.join(format!("client-{id}.property.profdata"));
    let prop_export = if prop_tests.is_empty() {
        None
    } else {
        run_suite_profile(binary, &prop_tests, &prop_raw)?;
        Some(export_profile_json(
            tools,
            &[prop_raw.as_path()],
            &prop_data,
            &binary.path,
            abs_file,
        )?)
    };

    let mut combined_raws: Vec<&Path> = Vec::new();
    if unit_export.is_some() {
        combined_raws.push(unit_raw.as_path());
    }
    if prop_export.is_some() {
        combined_raws.push(prop_raw.as_path());
    }
    let combined_export = if combined_raws.is_empty() {
        None
    } else {
        let combined_data = cov_work.join(format!("client-{id}.combined.profdata"));
        Some(export_profile_json(
            tools,
            &combined_raws,
            &combined_data,
            &binary.path,
            abs_file,
        )?)
    };

    Ok(ClientExports {
        combined: combined_export,
        property: (prop_tests, prop_export),
        unit: (unit_tests, unit_export),
    })
}

/// Collect and execute all unique public-client coverage measurements in parallel.
fn populate_client_cache(
    root: &Path,
    cov_work: &Path,
    tools: &LlvmTools,
    binaries: &BTreeMap<(&str, TargetKind, &str), InstrumentedBinary>,
    items: &[TargetItem<'_>],
) -> Result<BTreeMap<ClientKey, ClientExports>> {
    let mut seen = BTreeSet::new();
    let mut jobs: Vec<ClientKey> = Vec::new();
    for item in items {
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
                jobs.push(key);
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
                    jobs.push(key);
                }
            }
        }
    }
    let workers = thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .min(jobs.len().max(1));
    let cursor = AtomicUsize::new(0);
    let results: Result<Vec<Vec<(ClientKey, ClientExports)>>> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            handles.push(scope.spawn(|| -> Result<Vec<(ClientKey, ClientExports)>> {
                let mut local = Vec::new();
                loop {
                    let index = cursor.fetch_add(1, Ordering::Relaxed);
                    let Some(key) = jobs.get(index) else {
                        break;
                    };
                    let bin_key = (key.0.as_str(), key.1, key.2.as_str());
                    let binary = binaries
                        .get(&bin_key)
                        .context("missing instrumented binary for coverage client")?;
                    let exports = measure_client_exports(
                        cov_work, tools, binary, index, &key.3, &key.4, &key.5,
                    )?;
                    local.push((key.clone(), exports));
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
        for (key, exports) in batch {
            cache.insert(key, exports);
        }
    }
    Ok(cache)
}

/// Format one suite's span metrics as JSON.
fn suite_json(
    tests: &[String],
    export: Option<&Value>,
    abs_file: &Path,
    lines: (usize, usize),
) -> (bool, Value) {
    let Some(data) = export else {
        return (
            false,
            json!({
                "covered": false,
                "tests_run": [],
                "reason": "no matching tests found",
            }),
        );
    };
    let metrics = measure_span(data, abs_file, lines.0, lines.1);
    let covered = metrics.is_complete();
    (
        covered,
        json!({
            "covered": covered,
            "tests_run": tests,
            "metrics": metrics.to_json(),
        }),
    )
}

/// Measure standalone unit, property, and combined coverage for one public function.
fn measure_public_item(
    root: &Path,
    item: &TargetItem<'_>,
    cache: &BTreeMap<ClientKey, ClientExports>,
) -> Result<(bool, Value)> {
    let lines = span_lines(item.source, item.span);
    let abs_file = root.join(item.file);
    let unit_prefix = item.unit_prefixes.first().map_or("", String::as_str);
    let prop_prefix = item.property_prefixes.first().map_or("", String::as_str);
    let key = (
        item.package.to_owned(),
        item.target_kind,
        item.target_name.to_owned(),
        abs_file.clone(),
        unit_prefix.to_owned(),
        prop_prefix.to_owned(),
    );
    let exports = cache
        .get(&key)
        .context("missing cached public client coverage exports")?;
    let (unit_ok, unit_json) =
        suite_json(&exports.unit.0, exports.unit.1.as_ref(), &abs_file, lines);
    let (prop_ok, prop_json) = suite_json(
        &exports.property.0,
        exports.property.1.as_ref(),
        &abs_file,
        lines,
    );
    let (combined_ok, combined_json) = exports.combined.as_ref().map_or_else(
        || {
            (
                false,
                json!({
                    "covered": false,
                    "reason": "no matching unit or property tests found",
                }),
            )
        },
        |data| {
            let metrics = measure_span(data, &abs_file, lines.0, lines.1);
            let covered = metrics.is_complete();
            (
                covered,
                json!({
                    "covered": covered,
                    "metrics": metrics.to_json(),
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
    cache: &BTreeMap<ClientKey, ClientExports>,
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
        let exports = cache
            .get(&key)
            .context("missing cached private client coverage exports")?;
        let unit_ok = exports
            .unit
            .1
            .as_ref()
            .is_some_and(|data| measure_span(data, &abs_file, lines.0, lines.1).is_complete());
        let prop_ok = exports
            .property
            .1
            .as_ref()
            .is_some_and(|data| measure_span(data, &abs_file, lines.0, lines.1).is_complete());
        let combined_ok = exports
            .combined
            .as_ref()
            .is_some_and(|data| measure_span(data, &abs_file, lines.0, lines.1).is_complete());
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
    run_dir: &Path,
    items: &[TargetItem<'_>],
    journal: &Journal,
) -> Result<Summary> {
    let root = checkout.root();
    let tools = resolve_llvm_tools(root)?;
    let cov_target = cargo_target.join("rti/coverage-target");
    fs::create_dir_all(&cov_target)?;
    let cov_work = run_dir.join("coverage");
    fs::create_dir_all(&cov_work)?;

    let mut binaries: BTreeMap<(&str, TargetKind, &str), InstrumentedBinary> = BTreeMap::new();
    for item in items {
        let key = (item.package, item.target_kind, item.target_name);
        if let Entry::Vacant(entry) = binaries.entry(key) {
            let built = build_instrumented(
                checkout,
                &cov_target,
                &tools,
                item.package,
                item.target_kind,
                item.target_name,
            )?;
            entry.insert(built);
        }
    }

    let cache = populate_client_cache(root, &cov_work, &tools, &binaries, items)?;
    let mut rows = Vec::with_capacity(items.len());
    let mut all_passed = true;

    for item in items.iter().filter(|candidate| candidate.public) {
        let (passed, row) = measure_public_item(root, item, &cache)?;
        all_passed &= passed;
        journal.record("coverage_measured", None, &row)?;
        rows.push(row);
    }

    for item in items.iter().filter(|candidate| !candidate.public) {
        let (passed, row) = measure_private_item(root, item, &cache)?;
        all_passed &= passed;
        journal.record("coverage_measured", None, &row)?;
        rows.push(row);
    }

    Ok(Summary { all_passed, rows })
}
