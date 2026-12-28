//! Select the requested changes and bind their evidence to the working checkout.

#![cfg_attr(
    test,
    expect(
        clippy::self_named_module_files,
        reason = "separate fixture support uses the source-named module layout"
    )
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "present the orchestration in execution order"
)]
#![expect(
    clippy::question_mark_used,
    reason = "propagate each failed gate to its terminal report"
)]
#![expect(
    clippy::single_call_fn,
    reason = "give each run phase a named boundary"
)]
extern crate alloc;

use crate::Journal;
use crate::checkout::{Change, Checkout, CheckoutFailure, Comparison, git_command};
use crate::contains_edit;
use crate::coverage::{self, TargetItem};
use crate::discovery::DiscoveryError;
use crate::execution::{ExecutionError, Observation};
use crate::foundation::{self, FoundationError};
use crate::mutation::{Candidate, Challenge, MutantId, MutationCampaign};
use crate::selection::{self, Function, SelectionError, Target};
use crate::workspace::{
    TargetKind, WorkspaceError, all_production_targets_at,
    graph::{
        ExternalTestTargets, external_test_targets, is_non_workspace_manifest,
        non_production_rust_reason, normalize_relative, testable_target_sources,
        workspace_member_packages, workspace_relative,
    },
};
use alloc::collections::BTreeSet;
use alloc::collections::{BTreeMap, btree_map::Entry};
use anyhow::{Context as _, Result, ensure};
use core::num::NonZeroUsize;
use core::str;
use serde_json::{Value, json};

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Convert errors from source and qualification adapters at the orchestration boundary.
fn adapter<T>(result: Result<T, String>) -> Result<T> {
    result.map_err(anyhow::Error::msg)
}

/// Evaluate one serial campaign against a captured checkout.
type Evaluate =
    fn(&Checkout, &Path, &Path, &[Challenge], &mut Vec<Observation>) -> Result<(), ExecutionError>;

/// The three external verification operations used by a foreground run.
#[derive(Clone, Copy, Debug)]
pub struct Verification {
    /// Discover the native mutations in this working tree.
    pub inventory: fn(&Checkout) -> Result<Vec<Candidate>, DiscoveryError>,
    /// Verify declarative changes with the project's tools.
    pub foundation: fn(&Checkout, &Value) -> Result<Vec<String>, FoundationError>,
    /// Run the selected campaign and return its independently recorded observations.
    pub evaluate: Evaluate,
}

/// The request that selects which functions to challenge in the captured working tree.
#[derive(Clone, Copy, Debug)]
pub enum Request<'request> {
    /// Every public production function across all workspace library and binary targets.
    AllFunctions,
    /// Git comparison. With no reference, compare HEAD to the working tree.
    Diff(Option<&'request str>),
    /// An exact production identity in a workspace-relative file.
    Function {
        /// Path relative to the workspace root.
        file: &'request str,
        /// Qualified identity reported by RTI, including its module and type where applicable.
        identity: &'request str,
    },
}

/// Execution phases requested for a foreground run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Options {
    /// Run isolated per-function LLVM branch coverage for unit and property suites.
    pub coverage: bool,
    /// Stop evaluating further targets after the first coverage failure.
    pub fail_fast: bool,
    /// Optional worker limit for parallel coverage evaluation.
    pub jobs: Option<NonZeroUsize>,
    /// Run mutation verification (enabled by default unless only `--coverage` is passed).
    pub mutate: bool,
}

impl Default for Options {
    #[inline]
    fn default() -> Self {
        Self {
            coverage: true,
            fail_fast: false,
            jobs: None,
            mutate: true,
        }
    }
}

/// Check selected changes against the captured working tree using mutation-only compatibility options.
///
/// A complete run reports `passed` or `survived`. An `incomplete` run can retain
/// confirmed evidence. A `superseded` run discards evidence invalidated by a source edit.
/// Call [`verify_with_options`] with [`Options::default()`] to run both coverage and mutation.
#[inline]
#[must_use]
pub fn run(reference: Option<&str>, root: Result<PathBuf, String>, tools: &Verification) -> Value {
    verify(Request::Diff(reference), root, tools)
}

/// Verify a Git comparison or named function using mutation-only compatibility options.
///
/// For coverage + mutation (matching [`Options::default()`] and the CLI default) or fast
/// test-only mode, call [`verify_with_options`] directly.
#[inline]
#[must_use]
pub fn verify(request: Request<'_>, root: Result<PathBuf, String>, tools: &Verification) -> Value {
    verify_with_options(
        request,
        Options {
            coverage: false,
            fail_fast: false,
            jobs: None,
            mutate: true,
        },
        root,
        tools,
    )
}

/// Verify a requested scope with explicit coverage and mutation phase selection.
#[inline]
#[must_use]
#[expect(
    clippy::indexing_slicing,
    reason = "access named keys on a report object created by this run"
)]
pub fn verify_with_options(
    request: Request<'_>,
    options: Options,
    root: Result<PathBuf, String>,
    tools: &Verification,
) -> Value {
    let mut report = json!({
        "status":"incomplete", "working_tree":null, "scope":[], "mutants":[], "foundation_checks":[]
    });
    match request {
        Request::AllFunctions => {
            report["selection"] = json!("all public functions");
            report["scope_request"] = json!({"kind":"all-functions"});
        }
        Request::Diff(reference) => {
            report["selection"] = json!(reference.unwrap_or("HEAD versus working source"));
        }
        Request::Function { file, identity } => {
            report["selection"] = json!(format!("{identity} in {file}"));
            report["scope_request"] = json!({"kind":"function","file":file,"function":identity});
        }
    }
    if let Err(error) = adapter(root)
        .and_then(|path| foreground(&path.canonicalize()?, request, options, tools, &mut report))
    {
        report["mutants"] = json!([]);
        report["foundation_checks"] = json!([]);
        if let Some(fields) = report.as_object_mut() {
            let _removed_tests = fields.remove("tests");
        }
        let diagnostic = if let Some(cause) = report["error"].as_str() {
            error.context(cause.to_owned())
        } else {
            error
        };
        let superseded = report["status"] == "superseded";
        record_error(&mut report, &diagnostic, superseded);
    }
    report
}

/// Keep a changed checkout distinguishable from an uncompleted tool invocation.
fn record_error(report: &mut Value, error: &anyhow::Error, superseded: bool) {
    if superseded {
        report["mutants"] = json!([]);
        report["foundation_checks"] = json!([]);
        if let Some(fields) = report.as_object_mut() {
            let _removed_coverage = fields.remove("coverage");
            let _removed_tests = fields.remove("tests");
            let _removed_skipped = fields.remove("skipped");
            let _removed_zero_mutants = fields.remove("zero_mutant_functions");
        }
    }
    report["status"] = json!(if superseded {
        "superseded"
    } else {
        "incomplete"
    });
    report["error"] = json!(format!("{error:#}"));
}

/// Read Cargo's configured targets before admitting a run.
#[expect(
    clippy::absolute_paths,
    reason = "keep subprocess types scoped to the command port"
)]
fn metadata(
    root: &Path,
    run: impl FnOnce(&mut Command) -> Result<std::process::Output>,
) -> Result<Value> {
    let result = run(Command::new("cargo")
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .current_dir(root))?;
    ensure!(
        result.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(serde_json::from_slice(&result.stdout)?)
}

/// Resolve the build directory from the same Cargo metadata used for source capture.
fn cargo_target(project: &Value) -> Result<&Path> {
    project["target_directory"]
        .as_str()
        .map(Path::new)
        .context("missing Cargo target directory")
}

/// Map tracked and newly created Rust sources to their exact Proptest seed locations.
fn regression_paths(root: &Path, project: &Value) -> Result<Vec<PathBuf>> {
    let mut sources = BTreeSet::new();
    for package in workspace_member_packages(project)? {
        let manifest = Path::new(
            package["manifest_path"]
                .as_str()
                .context("missing package manifest")?,
        );
        let raw_manifest = workspace_relative(root, root, manifest)?;
        let normalized_manifest = normalize_relative(raw_manifest, true, manifest)?;
        let directory = normalized_manifest
            .parent()
            .context("manifest has no parent")?
            .to_owned();
        sources.insert((directory.clone(), directory.join("src")));
        for relative_entry in testable_target_sources(root, root, package)? {
            ensure!(
                relative_entry.starts_with(&directory),
                "target source lies outside its package"
            );
            let source = relative_entry
                .parent()
                .context("target source has no parent")?;
            sources.insert((directory.clone(), source.to_owned()));
        }
    }
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let listed = git_command(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
        ])
        .args(sources.iter().map(|entry| {
            let source = &entry.1;
            if source.as_os_str().is_empty() {
                Path::new(".")
            } else {
                source
            }
        }))
        .output()?;
    ensure!(
        listed.status.success(),
        "could not list working Rust sources"
    );
    let paths = str::from_utf8(&listed.stdout)?;
    let rust_sources: BTreeSet<_> = paths
        .split_terminator('\0')
        .map(Path::new)
        .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
        .collect();
    project_regression_paths(sources, &rust_sources)
}

/// Resolve default Proptest paths for the indexed Rust inputs.
fn project_regression_paths(
    sources: BTreeSet<(PathBuf, PathBuf)>,
    rust_sources: &BTreeSet<&Path>,
) -> Result<Vec<PathBuf>> {
    let mut seeds = BTreeSet::new();
    for (package, source) in sources {
        let conventional = source == package.join("src");
        if conventional {
            seeds.insert(package.join("proptest-regressions/lib.txt"));
        }
        for path in rust_sources.iter().filter(|path| path.starts_with(&source)) {
            let nearest_root = path
                .ancestors()
                .skip(1)
                .take_while(|parent| parent.starts_with(&package))
                .find(|parent| {
                    rust_sources.contains(parent.join("lib.rs").as_path())
                        || rust_sources.contains(parent.join("main.rs").as_path())
                });
            let seed = if let Some(crate_source) = nearest_root {
                let Some(parent) = crate_source.parent() else {
                    // Proptest uses the sibling of this checkout for a root-level entry.
                    continue;
                };
                parent
                    .join("proptest-regressions")
                    .join(path.strip_prefix(crate_source)?)
                    .with_extension("txt")
            } else if conventional {
                package
                    .join("proptest-regressions")
                    .join(path.strip_prefix(&source)?)
                    .with_extension("txt")
            } else {
                path.with_extension("proptest-regressions")
            };
            seeds.insert(seed);
        }
    }
    Ok(seeds.into_iter().collect())
}

/// Bind the complete run and its final report to the captured tree.
fn foreground(
    root: &Path,
    request: Request<'_>,
    options: Options,
    tools: &Verification,
    report: &mut Value,
) -> Result<()> {
    let project = metadata(root, |command| Ok(command.output()?))?;
    let target = cargo_target(&project)?;
    let seeds = regression_paths(root, &project)?;
    let checkout = Checkout::capture_attested(root, target, &seeds).map_err(|failure| {
        if matches!(failure, CheckoutFailure::Superseded(_)) {
            report["status"] = json!("superseded");
        }
        anyhow::Error::from(failure)
    })?;
    report["working_tree"] = json!(checkout.tree());
    let runs = root.join("target/rti");
    fs::create_dir_all(&runs)?;
    let dir = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(&runs)?
        .keep();
    let journal = Journal::create(&dir, checkout.tree().as_inner())?;
    report["events"] = json!(dir.join("events.jsonl"));
    // A final source check is required even on tool failure. A superseding edit
    // invalidates observations collected earlier in the same invocation.
    // Compare the first Cargo metadata with the result observed under checkout supervision.
    let observed = metadata(root, |command| Ok(checkout.run(command, &[])?));
    let targets_changed = observed.as_ref().is_ok_and(|value| value != &project);
    let result = observed.and_then(|_| {
        ensure!(
            !targets_changed,
            "superseded: Cargo targets changed while capturing working source"
        );
        checkout.check()?;
        assess(
            &checkout, &project, request, options, &dir, &journal, tools, report,
        )
    });
    let attested = checkout.finish_attested();
    let superseded = targets_changed || matches!(attested, Err(CheckoutFailure::Superseded(_)));
    let completed = attested.map_err(anyhow::Error::from);
    if completed.is_err() {
        report["mutants"] = json!([]);
        report["foundation_checks"] = json!([]);
        if let Some(object) = report.as_object_mut() {
            drop(object.remove("tests"));
        }
    }
    let outcome = match (result, completed) {
        (Err(work), Err(finish)) => Err(work.context(finish)),
        (work, finish) => finish.and(work),
    };
    if let Err(error) = outcome {
        record_error(report, &error, superseded);
        if report["status"] == "superseded" {
            journal.record("source_superseded", None, &report["error"])?;
        }
    }
    journal.finish(report)?;
    Ok(())
}

/// Pair a changed production declaration with its Cargo build target.
struct Owner {
    /// Cargo target that builds the working declaration.
    target: Target,
    /// Selected function, span and independent test scopes.
    function: Function,
}

/// Decode one side of a requested change without silently replacing bytes.
fn source<'source>(path: &Path, bytes: Option<&'source [u8]>) -> Result<Option<&'source str>> {
    bytes
        .map(str::from_utf8)
        .transpose()
        .with_context(|| format!("{} contains invalid UTF-8", path.display()))
}

/// Check whether a workspace member package enables Verus verification in Cargo metadata.
fn package_verifies(project: &Value, package_name: &str) -> Result<bool> {
    let package = workspace_member_packages(project)?
        .into_iter()
        .find(|package| package["name"].as_str() == Some(package_name))
        .context("missing Verus owner package")?;
    Ok(foundation::verifier_enabled(package)?)
}

/// Ghost declarations require both a local Verus owner and an actual package verification.
fn verifies_functions(
    project: &Value,
    target: &Target,
    path: &Path,
    functions: &[Function],
) -> Result<bool> {
    if !functions
        .iter()
        .any(|function| function.verus && function.file == path)
    {
        return Ok(false);
    }
    package_verifies(project, &target.package)
}

/// A changed path outside testable workspace production targets that diff scoping skipped cleanly.
struct SkippedFile {
    /// Workspace-relative path of the skipped change.
    path: PathBuf,
    /// Human-readable classification explaining why RTI skipped this file.
    reason: &'static str,
}

impl SkippedFile {
    /// Render this skipped entry for the run report and event journal.
    fn describe(&self) -> Value {
        json!({"path": self.path, "reason": self.reason})
    }
}

/// Functions and declarations selected by the diff, with each owner's captured source.
struct Scope {
    /// Working production functions reached by the selected source or test changes.
    owners: Vec<Owner>,
    /// Changed files that also require foundation checks.
    declarations: Vec<PathBuf>,
    /// Changed non-production files skipped cleanly during diff scoping.
    skipped: Vec<SkippedFile>,
    /// Working bytes, decoded once per owner file and shared by both validation stages.
    sources: BTreeMap<PathBuf, String>,
}

/// Decode the selected Rust source and confirm its nominal bindings against the working file.
fn checked_rust_source(change: &Change) -> Result<Option<&str>> {
    let selected = source(&change.path, change.after.as_deref())?;
    if change.after == change.working {
        return Ok(selected);
    }
    let original = selected.with_context(|| {
        format!(
            "selected Rust file was restored in the working tree at {}",
            change.path.display()
        )
    })?;
    let working = source(&change.path, change.working.as_deref())?.with_context(|| {
        format!(
            "selected Rust file is absent from the working tree at {}",
            change.path.display()
        )
    })?;
    ensure!(
        selection::same_nominal_names(original, working).with_context(|| format!(
            "failed to compare nominal bindings in {}",
            change.path.display()
        ))?,
        "selected nominal type names differ in the working tree at {}",
        change.path.display()
    );
    Ok(selected)
}

/// Resolve every production function (public and private) across all workspace library and binary targets.
fn all_functions_scope(checkout: &Checkout, project: &Value) -> Result<Scope> {
    let root = checkout.root();
    let targets = all_production_targets_at(root, project, &|path| {
        checkout
            .working_file(path)
            .map_err(WorkspaceError::source_read)
    })?;
    let mut by_identity = BTreeMap::new();
    let mut sources = BTreeMap::new();
    for target in targets {
        let relative = target.source().file().strip_prefix(root)?.to_owned();
        let functions = selection::all_functions_in_source(root, &relative, &target, &|path| {
            checkout
                .working_file(path)
                .map_err(SelectionError::source_read)
        })?;
        if functions.is_empty() {
            continue;
        }
        if let Entry::Vacant(entry) = sources.entry(relative.clone()) {
            let bytes = checkout
                .working_file(&relative)?
                .with_context(|| format!("{} missing in working source", relative.display()))?;
            let _source = entry.insert(String::from_utf8(bytes)?);
        }
        for function in functions {
            add_owner(&mut by_identity, &target, function)?;
        }
    }
    Ok(Scope {
        owners: by_identity.into_values().collect(),
        declarations: Vec::new(),
        skipped: Vec::new(),
        sources,
    })
}

/// Resolve one explicit function and keep its attested bytes for candidate validation.
fn named_scope(
    checkout: &Checkout,
    project: &Value,
    requested: &str,
    identity: &str,
) -> Result<Scope> {
    ensure!(
        !matches!(requested.rsplit('/').next(), Some("" | "." | "..")),
        "expected a workspace-relative source file: {requested}"
    );
    let requested_file = Path::new(requested);
    let normalized = requested_file
        .strip_prefix(".")
        .unwrap_or(requested_file)
        .components()
        .collect::<PathBuf>();
    let file = normalized.as_path();
    let source = checkout.working_file(file)?.with_context(|| {
        format!(
            "{} is missing from the captured working tree",
            file.display()
        )
    })?;
    let targets = selection::source_targets_at(checkout.root(), file, project, &|path| {
        checkout
            .working_file(path)
            .map_err(WorkspaceError::source_read)
    })?;
    let [target]: [Target; 1] = targets.try_into().map_err(|found: Vec<Target>| {
        anyhow::anyhow!(
            "{} belongs to {} build targets; expected one",
            file.display(),
            found.len()
        )
    })?;
    let function = selection::named_function(checkout.root(), file, &target, identity, &|path| {
        checkout
            .working_file(path)
            .map_err(SelectionError::source_read)
    })?;
    Ok(Scope {
        owners: vec![Owner { target, function }],
        declarations: Vec::new(),
        skipped: Vec::new(),
        sources: BTreeMap::from([(file.to_owned(), String::from_utf8(source)?)]),
    })
}

/// Classify a changed non-Rust file as a foundation declaration or a skippable auxiliary file.
fn classify_non_rust_change(
    path: &Path,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    declarations: &mut Vec<PathBuf>,
    skipped: &mut Vec<SkippedFile>,
) -> Result<()> {
    let strict_config = matches!(
        path.to_str(),
        Some("clippy.toml" | "Cargo.lock" | "rust-toolchain.toml")
    );
    let (Ok(before_text), Ok(after_text)) = (source(path, before), source(path, after)) else {
        if strict_config || foundation::classify(path, None, Some("")).is_ok() {
            let _before = source(path, before)?;
            let _after = source(path, after)?;
        }
        skipped.push(SkippedFile {
            path: path.to_owned(),
            reason: "auxiliary non-Rust file",
        });
        return Ok(());
    };
    match foundation::classify(path, before_text, after_text) {
        Ok(()) => declarations.push(path.to_owned()),
        Err(error) if strict_config => return Err(error.into()),
        Err(_) => skipped.push(SkippedFile {
            path: path.to_owned(),
            reason: "auxiliary non-Rust file",
        }),
    }
    Ok(())
}

/// Resolve the unique Cargo target owning `path`, or record a skippable non-production Rust source.
fn resolve_rust_target(
    root: &Path,
    path: &Path,
    comparison: &Comparison<'_>,
    project: &Value,
    skipped: &mut Vec<SkippedFile>,
) -> Result<Option<Target>> {
    let targets = match selection::source_targets_at(root, path, project, &|file| {
        comparison
            .working(file)
            .map_err(WorkspaceError::source_read)
    }) {
        Ok(targets) => targets,
        Err(target_error) if target_error.is_unclaimed_target() => {
            if let Some(reason) = non_production_rust_reason(root, path, project, &|file| {
                comparison
                    .working(file)
                    .map_err(WorkspaceError::source_read)
            })? {
                skipped.push(SkippedFile {
                    path: path.to_owned(),
                    reason,
                });
                return Ok(None);
            }
            return Err(target_error.into());
        }
        Err(target_error) => return Err(target_error.into()),
    };
    ensure!(
        targets.len() == 1,
        "{} belongs to {} build targets; target identity is ambiguous",
        path.display(),
        targets.len()
    );
    let target = targets
        .into_iter()
        .next()
        .context("source has no Cargo target")?;
    Ok(Some(target))
}

/// Resolve each executable, then qualify any remaining syntax in the diff.
fn scope(root: &Path, comparison: &Comparison<'_>, project: &Value) -> Result<Scope> {
    let changes = comparison.changes();
    let mut by_identity = BTreeMap::new();
    let mut declarations = Vec::new();
    let mut skipped = Vec::new();
    let mut unresolved = Vec::new();
    for change in changes {
        let path = &change.path;
        if path == Path::new(".rti-equivalents.toml") {
            continue;
        }
        if path.file_name().is_some_and(|name| name == "Cargo.toml") {
            if is_non_workspace_manifest(root, path, project)? {
                skipped.push(SkippedFile {
                    path: path.clone(),
                    reason: "non-workspace Cargo manifest",
                });
            }
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "rs") {
            classify_non_rust_change(
                path,
                change.before.as_deref(),
                change.after.as_deref(),
                &mut declarations,
                &mut skipped,
            )?;
            continue;
        }
        let target = match resolve_rust_target(root, path, comparison, project, &mut skipped) {
            Ok(Some(target)) => target,
            Ok(None) => continue,
            Err(target_error) => {
                let _checked = checked_rust_source(change)?;
                return Err(target_error);
            }
        };
        let before = source(&change.path, change.before.as_deref())?;
        let after = checked_rust_source(change)?;
        let result = selection::select_source(
            root,
            path,
            &target,
            &|file| comparison.before(file).map_err(SelectionError::source_read),
            &|file| comparison.after(file).map_err(SelectionError::source_read),
            &|file| {
                comparison
                    .working(file)
                    .map_err(SelectionError::source_read)
            },
        )?;
        if result.declarations_changed || result.functions.is_empty() {
            let verified = verifies_functions(project, &target, path, &result.functions)?;
            let (old, new) = if result.functions.is_empty() {
                (before.map(str::to_owned), after.map(str::to_owned))
            } else {
                (
                    before.map(|_| result.declarations_before),
                    after.map(|_| result.declarations_after),
                )
            };
            unresolved.push(PendingDeclaration {
                verified,
                path,
                directory: target.module_dir().strip_prefix(root)?.to_owned(),
                before: old,
                after: new,
                all_functions_selected: result.all_functions_selected,
            });
        }
        for function in result.functions {
            add_owner(&mut by_identity, &target, function)?;
        }
    }
    let owners: Vec<_> = by_identity.into_values().collect();
    let mut sources = BTreeMap::new();
    for owner in &owners {
        let file = owner.function.file.as_path();
        if let Entry::Vacant(entry) = sources.entry(file.to_owned()) {
            let bytes = comparison
                .working(file)?
                .with_context(|| format!("{} missing in working source", file.display()))?;
            let _source = entry.insert(String::from_utf8(bytes)?);
        }
    }
    qualify_declarations(unresolved, &sources, &mut declarations)?;
    qualify_manifests(root, changes, project, &owners, &mut declarations)?;
    Ok(Scope {
        owners,
        declarations,
        skipped,
        sources,
    })
}

/// One changed Rust source file awaiting declaration qualification.
struct PendingDeclaration<'source> {
    /// Whether the selected package verifies this file with Verus.
    verified: bool,
    /// Workspace-relative path of the changed Rust source file.
    path: &'source PathBuf,
    /// Cargo-resolved directory in which external child modules live.
    directory: PathBuf,
    /// Declaration projection before the change, absent for newly added files.
    before: Option<String>,
    /// Declaration projection after the change.
    after: Option<String>,
    /// Whether every executable function in the file was selected.
    all_functions_selected: bool,
}

/// Qualify changed declarations bottom-up so new multi-hop module routers reach selected owners.
fn qualify_declarations(
    unresolved: Vec<PendingDeclaration<'_>>,
    sources: &BTreeMap<PathBuf, String>,
    declarations: &mut Vec<PathBuf>,
) -> Result<()> {
    let selected: Vec<_> = sources
        .iter()
        .map(|(path, text)| (path.as_path(), text.as_str()))
        .collect();
    let unresolved_paths: Vec<PathBuf> =
        unresolved.iter().map(|entry| entry.path.clone()).collect();
    let mut routed: Vec<&Path> = sources.keys().map(PathBuf::as_path).collect();
    let passes = unresolved.len();
    let mut pending = unresolved;
    let mut last_errors = Vec::new();
    for _ in 0..passes {
        let mut remaining = Vec::new();
        let mut errors = Vec::new();
        for entry in pending {
            match foundation::classify_source(
                entry.path,
                &entry.directory,
                entry.before.as_deref(),
                entry.after.as_deref(),
                &selected,
                &routed,
                entry.all_functions_selected,
                entry.verified,
            ) {
                Ok(mounted) => {
                    if entry.before.is_none() && mounted {
                        routed.push(entry.path.as_path());
                    }
                }
                Err(reason) => {
                    errors.push((entry.path.as_path(), entry.directory.clone(), reason));
                    remaining.push(entry);
                }
            }
        }
        pending = remaining;
        last_errors = errors;
    }
    let failure_idx = last_errors
        .iter()
        .position(|candidate| {
            !last_errors
                .iter()
                .any(|other| other.0 != candidate.0 && other.0.starts_with(&candidate.1))
        })
        .or_else(|| (!last_errors.is_empty()).then_some(0));
    if let Some(index) = failure_idx {
        return Err(last_errors.swap_remove(index).2.into());
    }
    declarations.extend(unresolved_paths);
    Ok(())
}

/// Bind new manifest targets to changed functions in the package owning that manifest.
fn qualify_manifests(
    root: &Path,
    changes: &[Change],
    project: &Value,
    owners: &[Owner],
    declarations: &mut Vec<PathBuf>,
) -> Result<()> {
    for change in changes.iter().filter(|change| {
        change
            .path
            .file_name()
            .is_some_and(|name| name == "Cargo.toml")
    }) {
        if is_non_workspace_manifest(root, &change.path, project)? {
            continue;
        }
        let parent = change.path.parent().context("manifest has no directory")?;
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        let expected_manifest = normalize_relative(&change.path, true, &change.path)?;
        let package = workspace_member_packages(project)?
            .into_iter()
            .find(|entry| {
                entry["manifest_path"]
                    .as_str()
                    .map(Path::new)
                    .and_then(|declared| {
                        workspace_relative(root, &canonical, declared)
                            .and_then(|relative| normalize_relative(relative, true, declared))
                            .ok()
                    })
                    .as_deref()
                    == Some(expected_manifest.as_path())
            })
            .and_then(|entry| entry["name"].as_str());
        let in_package: Vec<_> = owners
            .iter()
            .filter(|owner| Some(owner.target.package.as_str()) == package)
            .filter_map(|owner| owner.function.file.strip_prefix(parent).ok())
            .collect();
        foundation::classify_manifest(
            source(&change.path, change.before.as_deref())?,
            source(&change.path, change.after.as_deref())?,
            &in_package,
        )?;
        declarations.push(change.path.clone());
    }
    Ok(())
}

/// One Cargo target and source-level identity from the working checkout.
type OwnerKey = (String, TargetKind, String, PathBuf, String);

/// Bind test-only and production edits to the same working declaration.
fn add_owner(
    owners: &mut BTreeMap<OwnerKey, Owner>,
    target: &Target,
    function: Function,
) -> Result<()> {
    let identity = (
        target.package.clone(),
        target.kind,
        target.name.clone(),
        function.file.clone(),
        function.identity.clone(),
    );
    match owners.entry(identity) {
        Entry::Occupied(entry) => {
            ensure!(
                entry.get().function == function,
                "inconsistent scope for {}",
                function.identity
            );
        }
        Entry::Vacant(entry) => {
            entry.insert(Owner {
                target: target.clone(),
                function,
            });
        }
    }
    Ok(())
}

impl Owner {
    /// Compile the suites for this candidate with the selected Cargo target and pre-resolved external prefixes.
    fn challenge(
        &self,
        candidate: &Candidate,
        verus_verified: bool,
        external: &ExternalTestTargets,
        collisions: Option<&selection::TargetExternalCollisions>,
    ) -> Result<Challenge> {
        let is_lib = self.target.kind != TargetKind::Bin;
        let mut external_unit_prefixes = Vec::new();
        let mut external_property_prefixes = Vec::new();
        for (idx, (unit_prefix, prop_prefix)) in self
            .function
            .unit_prefixes
            .iter()
            .zip(self.function.property_prefixes.iter())
            .enumerate()
        {
            let shorthand = self
                .function
                .external_prefixes
                .get(idx)
                .map_or("", String::as_str);
            for prefix in
                coverage::allowed_external_prefixes(unit_prefix, shorthand, collisions, true)?
            {
                if !external_unit_prefixes.contains(&prefix) {
                    external_unit_prefixes.push(prefix);
                }
            }
            for prefix in
                coverage::allowed_external_prefixes(prop_prefix, shorthand, collisions, false)?
            {
                if !external_property_prefixes.contains(&prefix) {
                    external_property_prefixes.push(prefix);
                }
            }
        }
        Ok(Challenge {
            candidate: candidate.clone(),
            external_property_prefixes,
            external_property_target: is_lib.then(|| external.property.clone()).flatten(),
            external_unit_prefixes,
            external_unit_target: is_lib.then(|| external.unit.clone()).flatten(),
            target_name: self.target.name.clone(),
            target_kind: self.target.kind,
            unit_prefixes: self.function.unit_prefixes.clone(),
            property_prefixes: self.function.property_prefixes.clone(),
            verus_verified,
        })
    }

    /// Include the production owner and its independent test scopes in the run report.
    fn describe(&self) -> Value {
        json!({
            "function":self.function.identity, "name":self.function.name,
            "file":self.function.file, "package":self.target.package, "target":self.target.name,
            "unit_prefixes":self.function.unit_prefixes,"property_prefixes":self.function.property_prefixes
        })
    }
}

/// Selection and required evidence for one mutation.
struct Planned {
    /// Mutation and the executable test scopes.
    challenge: Challenge,
    /// Production function that owns this mutation.
    function: String,
    /// A newly asserted equivalence must reproduce its specific lint.
    requires_lint: bool,
}

/// Planned mutations alongside selected functions that yielded no viable mutation sites.
struct MutationPlan {
    /// Selected mutations keyed by candidate ID.
    plan: BTreeMap<MutantId, Planned>,
    /// Selected functions whose spans yielded zero viable mutation sites.
    zero_mutants: Vec<Value>,
}

/// Attach each native mutation to its unique changed function in the actual checkout.
fn challenges(
    scope: &Scope,
    project: &Value,
    candidates: &[Candidate],
    changes: &[Change],
    shorthand_table: &selection::ExternalShorthandTable,
) -> Result<MutationPlan> {
    let working_files: BTreeMap<_, _> = changes
        .iter()
        .map(|change| (change.path.as_path(), change.working.as_deref()))
        .chain(
            scope
                .sources
                .iter()
                .map(|(path, source)| (path.as_path(), Some(source.as_bytes()))),
        )
        .collect();
    let edits = candidates
        .iter()
        .map(|candidate| {
            let span = candidate.validate()?;
            if let Some(working) = working_files.get(candidate.file.as_path()) {
                ensure!(
                    working.and_then(|bytes| bytes.get(candidate.start..candidate.end))
                        == Some(candidate.original.as_bytes()),
                    "mutation {} disagrees with captured bytes {}..{} of {}",
                    candidate.id,
                    candidate.start,
                    candidate.end,
                    candidate.file
                );
            }
            Ok((candidate, span))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut plan = BTreeMap::new();
    let mut zero_mutants = Vec::new();
    for owner in &scope.owners {
        let function = &owner.function;
        let verus_verified = function.verus && package_verifies(project, &owner.target.package)?;
        let external = if owner.target.kind == TargetKind::Bin {
            ExternalTestTargets::default()
        } else {
            external_test_targets(project, &owner.target.package)?
        };
        let campaign = if function.verus {
            MutationCampaign::Exec
        } else {
            MutationCampaign::Rust
        };
        let expected = (&owner.target.package, function.file.as_path(), campaign);
        let mut found = false;
        let collisions = shorthand_table.get(&(
            owner.target.package.clone(),
            owner.target.kind,
            owner.target.name.clone(),
        ));
        for (candidate, _) in edits.iter().copied().filter(|&(candidate, edit)| {
            (
                &candidate.package,
                candidate.file.as_path(),
                candidate.campaign,
            ) == expected
                && contains_edit(function.span, edit)
        }) {
            let item = Planned {
                challenge: owner.challenge(candidate, verus_verified, &external, collisions)?,
                function: function.identity.clone(),
                requires_lint: false,
            };
            ensure!(
                plan.insert(candidate.id.clone(), item).is_none(),
                "ambiguous function ownership for {}",
                candidate.id
            );
            found = true;
        }
        if !found {
            zero_mutants.push(json!({
                "function": function.identity,
                "file": function.file,
                "reason": "no viable mutation sites",
            }));
        }
    }
    Ok(MutationPlan { plan, zero_mutants })
}

/// Resolve a mutation explicitly selected by a change to the equivalence policy.
fn policy_owner(checkout: &Checkout, project: &Value, candidate: &Candidate) -> Result<Owner> {
    let root = checkout.root();
    let read = |path: &Path| checkout.working_file(path);
    let targets = selection::source_targets_at(root, candidate.file.as_path(), project, &|path| {
        checkout
            .working_file(path)
            .map_err(WorkspaceError::source_read)
    })?;
    let mut matching = targets
        .into_iter()
        .filter(|target| target.package == candidate.package);
    let target = matching
        .next()
        .context("policy mutation source has no Cargo target")?;
    ensure!(
        matching.next().is_none(),
        "ambiguous Cargo targets for policy mutation {}",
        candidate.id
    );
    let bytes = read(candidate.file.as_path())?
        .context("policy source missing from the captured checkout")?;
    let working = str::from_utf8(&bytes)?;
    let function = selection::resolve_edit_at(
        root,
        candidate.file.as_path(),
        &target,
        working,
        candidate.start..candidate.end,
        &|path| read(path).map_err(SelectionError::source_read),
    )?;
    let campaign = if function.verus {
        MutationCampaign::Exec
    } else {
        MutationCampaign::Rust
    };
    ensure!(
        candidate.campaign == campaign,
        "policy mutation {} uses campaign {} for a {campaign} function",
        candidate.id,
        candidate.campaign
    );
    Ok(Owner { target, function })
}

/// Replay every changed equivalence claim on the current working source.
#[expect(
    clippy::too_many_arguments,
    reason = "policy replay binds checkout, policy diff, metadata, inventory, shorthand collisions, plan, scope, and journal"
)]
fn include_policy(
    checkout: &Checkout,
    change: &Change,
    project: &Value,
    inventory: &[Candidate],
    shorthand_table: &mut selection::ExternalShorthandTable,
    plan: &mut BTreeMap<MutantId, Planned>,
    scope: &mut Value,
    journal: &Journal,
) -> Result<()> {
    use crate::equivalent;

    let claims: Vec<equivalent::PolicyCase> = equivalent::changed_at(
        checkout,
        source(&change.path, change.before.as_deref())?,
        source(&change.path, change.after.as_deref())?,
        inventory,
    )?;
    let mut selected = Vec::new();
    let mut required = Vec::new();
    for claim in &claims {
        let candidate = &claim.candidate;
        selected.push(&candidate.id);
        if claim.expects_lint {
            required.push(&candidate.id);
        }
        match plan.entry(candidate.id.clone()) {
            Entry::Occupied(mut entry) => {
                entry.get_mut().requires_lint = claim.expects_lint;
            }
            Entry::Vacant(entry) => {
                let owner = policy_owner(checkout, project, candidate)?;
                let verus_verified =
                    owner.function.verus && package_verifies(project, &owner.target.package)?;
                let external = if owner.target.kind == TargetKind::Bin {
                    ExternalTestTargets::default()
                } else {
                    external_test_targets(project, &owner.target.package)?
                };
                let description = owner.describe();
                let functions = scope.as_array_mut().context("invalid scope")?;
                if !functions.contains(&description) {
                    functions.push(description);
                }
                let target_key = (
                    owner.target.package.clone(),
                    owner.target.kind,
                    owner.target.name.clone(),
                );
                if !shorthand_table.contains_key(&target_key) {
                    let selected_files = BTreeSet::from([owner.function.file.clone()]);
                    let target_keys = BTreeSet::from([target_key.clone()]);
                    let extra = target_collisions_for_keys(
                        checkout,
                        project,
                        &target_keys,
                        &selected_files,
                    )?;
                    shorthand_table.extend(extra);
                }
                let fallback_incomplete = selection::TargetExternalCollisions {
                    incomplete: true,
                    ..selection::TargetExternalCollisions::default()
                };
                let collisions = shorthand_table.get(&target_key).or_else(|| {
                    (external.unit.is_some() || external.property.is_some())
                        .then_some(&fallback_incomplete)
                });
                entry.insert(Planned {
                    challenge: owner.challenge(candidate, verus_verified, &external, collisions)?,
                    function: owner.function.identity,
                    requires_lint: claim.expects_lint,
                });
            }
        }
    }
    journal.record(
        "policy_mutations_selected",
        None,
        &json!({"mutants":selected,"requires_named_lint":required}),
    )?;
    Ok(())
}

vstd::prelude::verus! {
    /// Cardinality of the observations received for one planned mutant.
    #[derive(Clone, Copy)]
    enum Observations {
        /// No observation has arrived.
        Missing,
        /// Exactly one observation can be attributed to the mutant.
        One,
        /// Conflicting or repeated observations invalidate this mutant's result.
        Multiple,
    }

    impl Observations {
        /// Count the next observation without overflow or a second stored witness.
        const fn observe(self) -> (next: Self)
            ensures
                !(next is Missing),
                (next is One) == (self is Missing),
        {
            match self {
                Self::Missing => Self::One,
                Self::One | Self::Multiple => Self::Multiple,
            }
        }

        /// A row can be published if and only if exactly one observation was received for its ID.
        const fn unique(self) -> (publish: bool)
            ensures publish == (self is One),
        {
            match self {
                Self::One => true,
                Self::Missing | Self::Multiple => false,
            }
        }
    }
}

/// Compute 1-based `(line, column)` for a UTF-8 byte offset within `source`.
fn byte_offset_location(source: &str, offset: usize) -> Option<(usize, usize)> {
    let prefix = source.get(..offset)?;
    let line = prefix.matches('\n').count().checked_add(1)?;
    let line_tail = prefix.rsplit('\n').next().unwrap_or(prefix);
    let column = line_tail.chars().count().checked_add(1)?;
    Some((line, column))
}

/// Build the JSON report row for one corroborated mutant observation.
#[expect(
    clippy::indexing_slicing,
    reason = "JSON object keys are created and assigned on this row"
)]
fn format_mutant_row(
    item: &Planned,
    observation: &Observation,
    sources: &BTreeMap<PathBuf, String>,
) -> Value {
    let (outcome, suites) = observation.evidence.report_labels();
    let candidate = &item.challenge.candidate;
    let mut row = json!({
        "id": observation.id,
        "file": candidate.file,
        "function": item.function,
        "original": candidate.original,
        "replacement": candidate.replacement,
        "outcome": outcome,
        "closed": observation.evidence.closed(),
        "evidence": observation.evidence,
        "detail": observation.detail,
    });
    if let Some((line, column)) = sources
        .get(candidate.file.as_path())
        .and_then(|text| byte_offset_location(text, candidate.start))
    {
        row["line"] = json!(line);
        row["column"] = json!(column);
    }
    if let Some((unit, property)) = suites {
        row["unit"] = json!(unit);
        row["property"] = json!(property);
    }
    row
}

/// Publish only observations attributable to a mutation in this run.
fn results(
    pending: BTreeMap<MutantId, Planned>,
    observations: Vec<Observation>,
    sources: &BTreeMap<PathBuf, String>,
    completion: Result<()>,
    report: &mut Value,
) -> Result<()> {
    use crate::CheckEvidence;

    let mut attribution: BTreeMap<_, _> = pending
        .into_iter()
        .map(|(id, item)| (id, (item, Observations::Missing)))
        .collect();
    let mut errors = Vec::new();
    for observation in &observations {
        let id = &observation.id;
        if let Some(slot) = attribution.get_mut(id) {
            slot.1 = slot.1.observe();
        } else {
            errors.push(format!("unexpected mutation result {id}"));
        }
    }
    let mut missing = Vec::new();
    attribution.retain(|id, slot| {
        match slot.1 {
            Observations::Multiple => errors.push(format!("duplicate mutation result {id}")),
            Observations::Missing if completion.is_ok() => missing.push(id.clone()),
            Observations::Missing | Observations::One => {}
        }
        slot.1.unique()
    });
    if !missing.is_empty() {
        errors.push(format!("missing mutation results for {missing:?}"));
    }
    let mut closed = true;
    let mut unconfirmed_claims = Vec::new();
    let rows = report["mutants"]
        .as_array_mut()
        .context("invalid report mutant list")?;
    for observation in observations {
        let id = &observation.id;
        let Some((item, _)) = attribution.remove(id) else {
            continue;
        };
        if item.requires_lint {
            use crate::{PropertyOutcome, UnitOutcome};
            match observation.evidence {
                CheckEvidence::EquivalentByLint => {}
                CheckEvidence::Suites(UnitOutcome::Killed, _)
                | CheckEvidence::Suites(_, PropertyOutcome::Killed) => {
                    errors.push(format!(
                        "new equivalence policy for {id} is contradicted by a test failure"
                    ));
                }
                CheckEvidence::Proof | CheckEvidence::Structure => {
                    errors.push(format!(
                        "new equivalence policy for {id} cannot be verified because the mutant was rejected before tests"
                    ));
                }
                CheckEvidence::Open | CheckEvidence::Suites(..) => {
                    unconfirmed_claims.push(observation.id.clone());
                }
            }
        }
        closed &= observation.evidence.closed();
        rows.push(format_mutant_row(&item, &observation, sources));
    }
    if !unconfirmed_claims.is_empty() {
        let unconfirmed: Vec<&str> = unconfirmed_claims
            .iter()
            .map(|id| id.as_inner().as_str())
            .collect();
        errors.push(format!(
            "new equivalence policy for {} did not produce its named lint",
            unconfirmed.join(", ")
        ));
    }
    if !errors.is_empty() {
        let reason = errors.join("; ");
        if let Err(cause) = completion {
            return Err(cause.context(reason));
        }
        anyhow::bail!(reason);
    }
    completion?;
    report["status"] = json!(if closed { "passed" } else { "survived" });
    Ok(())
}

/// Bind introduced names in already-existing Rust sources to the selected Git parent.
fn nominal_check(
    checkout: &Checkout,
    comparison: &Comparison<'_>,
    declarations: &[PathBuf],
    journal: &Journal,
    project: &Value,
) -> Result<Option<String>> {
    use crate::nominal;
    use alloc::collections::BTreeSet;

    let mut names = BTreeSet::new();
    for change in comparison.changes() {
        if change.path.extension().is_none_or(|ext| ext != "rs")
            || !declarations.contains(&change.path)
        {
            continue;
        }
        let (Some(before), Some(after)) = (
            source(&change.path, change.before.as_deref())?,
            source(&change.path, change.after.as_deref())?,
        ) else {
            continue;
        };
        names.extend(selection::introduced_nominals(before, after)?);
    }
    if names.is_empty() {
        return Ok(None);
    }
    journal.record(
        "nominal_parent_requested",
        None,
        &json!({"left_endpoint":comparison.left_endpoint(),"names":names}),
    )?;
    Ok(nominal::qualify(
        checkout,
        comparison.left_endpoint(),
        &names,
        project,
    )?)
}

/// Project every owner in `scope` to a `TargetItem` using pre-resolved external test targets.
fn build_target_items<'scope>(
    scope: &'scope Scope,
    external_by_package: &'scope BTreeMap<&'scope str, ExternalTestTargets>,
) -> Result<Vec<TargetItem<'scope>>> {
    scope
        .owners
        .iter()
        .map(|owner| {
            let source = scope.sources.get(&owner.function.file).with_context(|| {
                format!(
                    "missing working source for {}",
                    owner.function.file.display()
                )
            })?;
            let external = (owner.target.kind != TargetKind::Bin)
                .then(|| external_by_package.get(owner.target.package.as_str()))
                .flatten();
            Ok(TargetItem {
                external_prefixes: owner.function.external_prefixes.as_slice(),
                external_property_target: external.and_then(|ext| ext.property.as_deref()),
                external_unit_target: external.and_then(|ext| ext.unit.as_deref()),
                file: owner.function.file.as_path(),
                identity: owner.function.identity.as_str(),
                package: owner.target.package.as_str(),
                property_prefixes: owner.function.property_prefixes.as_slice(),
                public: owner.function.public,
                source: source.as_str(),
                span: owner.function.span,
                target_kind: owner.target.kind,
                target_name: owner.target.name.as_str(),
                unit_prefixes: owner.function.unit_prefixes.as_slice(),
            })
        })
        .collect::<Result<Vec<_>>>()
}

/// Collect active external `[[test]]` targets for every non-binary package represented in `scope`.
fn package_external_tests<'scope>(
    project: &Value,
    scope: &'scope Scope,
) -> Result<BTreeMap<&'scope str, ExternalTestTargets>> {
    let mut external_by_package: BTreeMap<&'scope str, ExternalTestTargets> = BTreeMap::new();
    for owner in &scope.owners {
        if owner.target.kind != TargetKind::Bin {
            let pkg = owner.target.package.as_str();
            if let Entry::Vacant(entry) = external_by_package.entry(pkg) {
                let targets = external_test_targets(project, pkg)?;
                let _inserted = entry.insert(targets);
            }
        }
    }
    Ok(external_by_package)
}

/// Compute per-target shorthand and canonical-prefix collisions for a specific set of target keys.
fn target_collisions_for_keys(
    checkout: &Checkout,
    project: &Value,
    target_keys: &BTreeSet<(String, TargetKind, String)>,
    selected_files: &BTreeSet<PathBuf>,
) -> Result<selection::ExternalShorthandTable> {
    if target_keys.is_empty() {
        return Ok(selection::ExternalShorthandTable::new());
    }
    let root = checkout.root();
    let targets = all_production_targets_at(root, project, &|path| {
        checkout
            .working_file(path)
            .map_err(WorkspaceError::source_read)
    })?;
    let relevant: Vec<_> = targets
        .into_iter()
        .filter(|target| {
            target_keys.contains(&(target.package.clone(), target.kind, target.name.clone()))
        })
        .collect();
    Ok(selection::external_shorthand_table(
        root,
        &relevant,
        selected_files,
        &|path| {
            checkout
                .working_file(path)
                .map_err(SelectionError::source_read)
        },
    )?)
}

/// Compute per-target shorthand and canonical-prefix collisions across every target in `scope`.
fn external_shorthand_collisions(
    checkout: &Checkout,
    project: &Value,
    scope: &Scope,
) -> Result<selection::ExternalShorthandTable> {
    let target_keys: BTreeSet<(String, TargetKind, String)> = scope
        .owners
        .iter()
        .map(|owner| {
            (
                owner.target.package.clone(),
                owner.target.kind,
                owner.target.name.clone(),
            )
        })
        .collect();
    let selected_files: BTreeSet<PathBuf> = scope
        .owners
        .iter()
        .map(|owner| owner.function.file.clone())
        .collect();
    target_collisions_for_keys(checkout, project, &target_keys, &selected_files)
}

/// Execute isolated per-function coverage for every owner in `scope`.
fn run_coverage(
    checkout: &Checkout,
    project: &Value,
    scope: &Scope,
    options: Options,
    journal: &Journal,
) -> Result<coverage::Summary> {
    let external_by_package = package_external_tests(project, scope)?;
    let shorthand_table = external_shorthand_collisions(checkout, project, scope)?;
    let items = build_target_items(scope, &external_by_package)?;
    Ok(coverage::run(
        checkout,
        cargo_target(project)?,
        Some(project),
        &items,
        &shorthand_table,
        options.jobs,
        options.fail_fast,
        journal,
    )?)
}

/// Execute a fast aggregate pass of selected unit and property tests without coverage or mutation.
fn run_tests_only(
    checkout: &Checkout,
    project: &Value,
    scope: &Scope,
    options: Options,
    journal: &Journal,
) -> Result<coverage::TestSummary> {
    let external_by_package = package_external_tests(project, scope)?;
    let shorthand_table = external_shorthand_collisions(checkout, project, scope)?;
    let items = build_target_items(scope, &external_by_package)?;
    Ok(coverage::run_tests(
        checkout,
        cargo_target(project)?,
        Some(project),
        &items,
        &shorthand_table,
        options.jobs,
        options.fail_fast,
        journal,
    )?)
}

/// Plan and evaluate mutations for the resolved scope, handling zero-mutant functions cleanly.
#[expect(
    clippy::too_many_arguments,
    reason = "mutation orchestration binds checkout, metadata, scope, policy change, run dir, journal, tools, and report"
)]
fn run_mutations(
    checkout: &Checkout,
    project: &Value,
    scope: &Scope,
    changes: &[Change],
    policy_change: Option<&Change>,
    dir: &Path,
    journal: &Journal,
    tools: &Verification,
    report: &mut Value,
) -> Result<()> {
    let inventory = (tools.inventory)(checkout)?;
    let mut shorthand_table = external_shorthand_collisions(checkout, project, scope)?;
    let MutationPlan {
        mut plan,
        zero_mutants,
    } = challenges(scope, project, &inventory, changes, &shorthand_table)?;
    if !zero_mutants.is_empty() {
        report["zero_mutant_functions"] = json!(zero_mutants);
        journal.record(
            "zero_mutant_functions",
            None,
            &report["zero_mutant_functions"],
        )?;
    }
    if let Some(change) = policy_change {
        include_policy(
            checkout,
            change,
            project,
            &inventory,
            &mut shorthand_table,
            &mut plan,
            &mut report["scope"],
            journal,
        )?;
    }
    if plan.is_empty() {
        report["status"] = json!("passed");
        return Ok(());
    }
    let selected: Vec<_> = plan.values().map(|item| item.challenge.clone()).collect();
    let mut sources = scope.sources.clone();
    for item in &selected {
        let file = item.candidate.file.as_path();
        if let Entry::Vacant(entry) = sources.entry(file.to_owned())
            && let Some(bytes) = checkout.working_file(file)?
            && let Ok(text) = String::from_utf8(bytes)
        {
            let _inserted = entry.insert(text);
        }
    }
    let mut observations = Vec::new();
    let completion = (tools.evaluate)(
        checkout,
        cargo_target(project)?,
        dir,
        &selected,
        &mut observations,
    );
    results(
        plan,
        observations,
        &sources,
        completion.map_err(Into::into),
        report,
    )
}

/// Execute baseline and scoped challenges, leaving recovery and terminal publication to the caller.
#[expect(
    clippy::indexing_slicing,
    reason = "access named keys on a report object created by this run"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "orchestration binds captured checkout, Cargo metadata, request, options, run dir, journal, tools, and report"
)]
fn assess(
    checkout: &Checkout,
    project: &Value,
    request: Request<'_>,
    options: Options,
    dir: &Path,
    journal: &Journal,
    tools: &Verification,
    report: &mut Value,
) -> Result<()> {
    let root = checkout.root();
    let comparison;
    let (scope, changes, parent) = match request {
        Request::AllFunctions => (all_functions_scope(checkout, project)?, [].as_slice(), None),
        Request::Diff(reference) => {
            comparison = checkout.comparison(reference)?;
            (
                scope(root, &comparison, project)?,
                comparison.changes(),
                Some(&comparison),
            )
        }
        Request::Function { file, identity } => (
            named_scope(checkout, project, file, identity)?,
            [].as_slice(),
            None,
        ),
    };
    report["scope"] = json!(scope.owners.iter().map(Owner::describe).collect::<Vec<_>>());
    let mut selected_scope = json!({"functions":report["scope"],"declarations":scope.declarations});
    if !scope.skipped.is_empty() {
        let skipped_rows: Vec<_> = scope.skipped.iter().map(SkippedFile::describe).collect();
        report["skipped"] = json!(skipped_rows);
        selected_scope["skipped"] = report["skipped"].clone();
    }
    if let Some(explicit) = report.get("scope_request") {
        selected_scope["request"] = explicit.clone();
    }
    let nominal = parent
        .map(|prior| nominal_check(checkout, prior, &scope.declarations, journal, project))
        .transpose()?
        .flatten();
    if let Some(description) = nominal.as_deref() {
        selected_scope["nominal_check"] = json!(description);
    }
    journal.record("scope_selected", None, &selected_scope)?;
    if !scope.declarations.is_empty() {
        let mut checks = (tools.foundation)(checkout, project)?;
        ensure!(!checks.is_empty(), "empty foundation receipt");
        checks.extend(nominal);
        report["foundation_checks"] = json!(checks);
        journal.record("foundation_passed", None, &report["foundation_checks"])?;
        checkout.check()?;
    }
    let policy_change = changes
        .iter()
        .find(|change| change.path == Path::new(".rti-equivalents.toml"));
    if policy_change.is_some() && !options.mutate {
        anyhow::bail!("equivalence policy .rti-equivalents.toml changed; rerun with --mutate");
    }
    if scope.owners.is_empty() && policy_change.is_none() {
        ensure!(
            !scope.declarations.is_empty() || !scope.skipped.is_empty(),
            "no selected functions or declarations"
        );
        report["status"] = json!("passed");
        return Ok(());
    }
    if !options.coverage && !options.mutate {
        let summary = run_tests_only(checkout, project, &scope, options, journal)?;
        report["tests"] = summary.report;
        report["status"] = json!(if summary.passed { "passed" } else { "failed" });
        return Ok(());
    }
    if options.coverage {
        let summary = run_coverage(checkout, project, &scope, options, journal)?;
        report["coverage"] = json!(summary.rows);
        if !options.mutate || !summary.all_passed {
            report["status"] = json!(if summary.all_passed {
                "passed"
            } else {
                "survived"
            });
            return Ok(());
        }
    }
    run_mutations(
        checkout,
        project,
        &scope,
        changes,
        policy_change,
        dir,
        journal,
        tools,
        report,
    )
}

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests {
    mod options {
        mod default {
            use super::super::super::Options;

            #[test]
            fn defaults_to_coverage_and_mutation() {
                assert_eq!(
                    Options::default(),
                    Options {
                        coverage: true,
                        fail_fast: false,
                        jobs: None,
                        mutate: true,
                    }
                );
            }
        }
    }
    mod verify_with_options {
        #![expect(
            clippy::indexing_slicing,
            reason = "test assertions inspect named keys on report objects"
        )]
        use super::super::{Options, Request, Verification, verify_with_options};
        use crate::execution::ExecutionError;
        use std::io;

        #[test]
        fn tags_all_functions_and_diff_and_function_requests() {
            let tools = Verification {
                inventory: |_| Ok(Vec::new()),
                foundation: |_, _| Ok(Vec::new()),
                evaluate: |_, _, _, _, _| Err(ExecutionError::Io(io::Error::other("unused"))),
            };
            let all_rep = verify_with_options(
                Request::AllFunctions,
                Options {
                    coverage: true,
                    fail_fast: false,
                    jobs: None,
                    mutate: false,
                },
                Err("missing repo".to_owned()),
                &tools,
            );
            assert_eq!(all_rep["status"], "incomplete");
            assert_eq!(all_rep["scope_request"]["kind"], "all-functions");

            let diff_rep = verify_with_options(
                Request::Diff(Some("HEAD")),
                Options::default(),
                Err("missing repo".to_owned()),
                &tools,
            );
            assert_eq!(diff_rep["selection"], "HEAD");

            let fn_rep = verify_with_options(
                Request::Function {
                    file: "src/lib.rs",
                    identity: "demo",
                },
                Options::default(),
                Err("missing repo".to_owned()),
                &tools,
            );
            assert_eq!(fn_rep["scope_request"]["kind"], "function");
        }

        #[test]
        fn runs_fast_aggregate_test_mode_end_to_end() -> super::super::test_support::TestResult {
            super::super::test_support::fast_aggregate_test_mode()
        }

        #[test]
        fn enforces_attestation_out_dir_freshness_and_external_prefixes()
        -> super::super::test_support::TestResult {
            super::super::test_support::fast_mode_attestation_and_external_guards()
        }

        #[test]
        fn enforces_bin_depfile_mixed_cache_and_scoped_external_guards()
        -> super::super::test_support::TestResult {
            super::super::test_support::round3_regression_guards()
        }
    }
    mod verify {
        use super::super::test_support::TestResult;
        #[test]
        fn preserves_a_completed_explicit_survivor() -> TestResult {
            super::super::test_support::named_request("parser", false)
        }

        #[test]
        fn stays_mutation_only_while_options_default_enables_coverage_and_mutate() -> TestResult {
            super::super::test_support::verify_runs_mutation_only()
        }
    }
    mod run {
        use super::super::{git_command, project_regression_paths, regression_paths, test_support};
        use core::iter::once;
        use serde_json::json;
        use std::{
            fs,
            path::{Path, PathBuf},
        };
        use test_support::{TestResult, ensure_ok};

        #[test]
        fn ignores_default_seed_outside_the_checkout_root() -> TestResult {
            let sources = once((PathBuf::new(), PathBuf::new())).collect();
            let inputs = [Path::new("lib.rs"), Path::new("parser.rs")]
                .into_iter()
                .collect();
            ensure_ok(
                project_regression_paths(sources, &inputs)?.is_empty(),
                "expected no regression paths outside checkout root",
            )
        }

        #[test]
        fn includes_new_rust_sources_and_ignores_generated_files() -> TestResult {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path().canonicalize()?;
            ensure_ok(
                git_command(&root).arg("init").output()?.status.success(),
                "git init failed",
            )?;
            fs::create_dir_all(root.join("src"))?;
            fs::write(root.join(".gitignore"), "src/generated.rs\n")?;
            fs::write(root.join("src/new_module.rs"), "")?;
            fs::write(root.join("src/generated.rs"), "")?;
            fs::write(root.join("build.rs"), "")?;
            fs::write(root.join("unrelated.rs"), "")?;
            fs::create_dir_all(root.join("member"))?;
            fs::write(root.join("member/lib.rs"), "")?;
            fs::write(root.join("member/inner.rs"), "")?;
            let project = json!({
                "workspace_members": ["root", "member"],
                "packages": [
                    {"id": "root", "manifest_path": root.join("Cargo.toml"), "targets": [
                        {"kind": ["custom-build"], "src_path": root.join("build.rs")}
                    ]},
                    {"id": "member", "manifest_path": root.join("member/Cargo.toml"), "targets": [
                        {"kind": ["lib"], "src_path": root.join("member/lib.rs")}
                    ]},
                ]
            });
            ensure_ok(
                regression_paths(&root, &project)?
                    == [
                        PathBuf::from("member/proptest-regressions/lib.txt"),
                        PathBuf::from("proptest-regressions/inner.txt"),
                        PathBuf::from("proptest-regressions/lib.txt"),
                        PathBuf::from("proptest-regressions/new_module.txt"),
                    ],
                "unexpected regression paths",
            )
        }

        #[test]
        fn projects_custom_target_regression_paths() -> TestResult {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path().canonicalize()?;
            ensure_ok(
                git_command(&root).arg("init").output()?.status.success(),
                "git init failed",
            )?;
            fs::create_dir_all(root.join("custom/probe"))?;
            fs::create_dir_all(root.join("other"))?;
            for path in ["custom/lib.rs", "custom/probe/case.rs", "other/entry.rs"] {
                fs::write(root.join(path), "")?;
            }
            let project = json!({
                "workspace_members": ["root"],
                "packages": [{
                    "id": "root",
                    "manifest_path": root.join("Cargo.toml"),
                    "targets": [
                        {"kind": ["lib"], "src_path": root.join("custom/lib.rs")},
                        {"kind": ["bin"], "src_path": root.join("other/entry.rs")},
                    ],
                }]
            });
            let seeds = regression_paths(&root, &project)?;
            for seed in [
                "proptest-regressions/probe/case.txt",
                "other/entry.proptest-regressions",
            ] {
                ensure_ok(
                    seeds.contains(&PathBuf::from(seed)),
                    format!("missing seed {seed}"),
                )?;
            }
            Ok(())
        }

        #[test]
        fn ignores_ineligible_targets_and_normalizes_target_sources() -> TestResult {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path().canonicalize()?;
            ensure_ok(
                git_command(&root).arg("init").output()?.status.success(),
                "git init failed",
            )?;
            fs::create_dir_all(root.join("crates/app/src"))?;
            fs::create_dir_all(root.join("crates/app/custom"))?;
            fs::create_dir_all(root.join("fuzz"))?;
            for file in [
                "crates/app/src/lib.rs",
                "crates/app/custom/entry.rs",
                "fuzz/wire_input.rs",
                "demo.rs",
                "unrelated.rs",
            ] {
                fs::write(root.join(file), "")?;
            }
            let project = json!({
                "workspace_members": ["app"],
                "packages": [
                    {
                        "id": "app",
                        "name": "app",
                        "manifest_path": root.join("crates/app/Cargo.toml"),
                        "features": {"default": [], "inference-fuzz": []},
                        "targets": [
                            {"name": "app", "kind": ["lib"], "src_path": root.join("crates/app/src/../custom/entry.rs"), "test": true},
                            {"name": "wire-input", "kind": ["bin"], "src_path": root.join("fuzz/wire_input.rs"), "required-features": ["inference-fuzz"], "test": false},
                            {"name": "demo", "kind": ["example"], "src_path": root.join("demo.rs"), "test": false}
                        ]
                    },
                    {
                        "id": "excluded",
                        "name": "excluded",
                        "manifest_path": root.join("excluded/Cargo.toml"),
                        "targets": [
                            {"name": "excluded", "kind": ["lib"], "src_path": root.join("unrelated.rs"), "test": true}
                        ]
                    }
                ]
            });
            let seeds = regression_paths(&root, &project)?;
            ensure_ok(
                seeds.contains(&PathBuf::from("crates/app/proptest-regressions/lib.txt")),
                "missing default lib seed",
            )?;
            ensure_ok(
                seeds.contains(&PathBuf::from(
                    "crates/app/custom/entry.proptest-regressions",
                )),
                "missing normalized custom entry seed",
            )?;
            ensure_ok(
                !seeds.contains(&PathBuf::from("unrelated.proptest-regressions")),
                "unexpected excluded package seed",
            )?;
            ensure_ok(
                !seeds.contains(&PathBuf::from("demo.proptest-regressions")),
                "unexpected example target seed",
            )?;
            ensure_ok(
                !seeds.contains(&PathBuf::from("fuzz/wire_input.proptest-regressions")),
                "unexpected feature-gated bin seed",
            )
        }

        #[test]
        fn rejects_nominal_drift_in_a_committed_selection() -> TestResult {
            test_support::nominal_drift()
        }

        #[test]
        fn checks_committed_and_dirty_type_bindings() -> TestResult {
            test_support::nominal_changes("Record")
        }

        #[test]
        fn binds_declarations_to_the_verified_package_and_source() -> TestResult {
            test_support::declarations("inspect", true, u8::MAX)
        }

        #[test]
        fn qualifies_multi_hop_module_routers() -> TestResult {
            test_support::nested_module_routers("zeta")
        }

        #[test]
        fn skips_non_production_diff_files_and_rejects_src_orphans() -> TestResult {
            test_support::skips_non_production_diff_files()
        }

        #[test]
        fn passes_with_explicit_evidence_when_selected_function_has_zero_mutants() -> TestResult {
            test_support::zero_mutant_function()
        }

        #[test]
        fn verifies_selected_source_and_reports_independent_outcomes() -> TestResult {
            test_support::campaign("parse", 0, false)?;
            test_support::campaign("encode", u8::MAX, true)
        }
    }
}

#[cfg(test)]
mod proptests {
    mod options {
        mod default {
            use super::super::super::Options;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 8, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn always_enables_coverage_and_mutate(_seed in any::<u8>()) {
                    let defaults = Options::default();
                    prop_assert!(defaults.coverage);
                    prop_assert!(defaults.mutate);
                }
            }
        }
    }
    mod verify_with_options {
        #![expect(
            clippy::indexing_slicing,
            reason = "test assertions inspect named keys on report objects"
        )]
        use super::super::{Options, Request, Verification, verify_with_options};
        use proptest::prelude::*;
        use proptest::test_runner::FileFailurePersistence;

        proptest! {
            #![proptest_config(ProptestConfig { cases: 8, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
            #[test]
            fn records_scope_request_metadata_across_modes(
                name in "fn_[a-z]{1,6}",
                coverage in any::<bool>(),
                mutate in any::<bool>(),
            ) {
                use crate::execution::ExecutionError;
                use std::io;
                let tools = Verification {
                    inventory: |_| Ok(Vec::new()),
                    foundation: |_, _| Ok(Vec::new()),
                    evaluate: |_, _, _, _, _| Err(ExecutionError::Io(io::Error::other("unused"))),
                };
                let opts = Options {
                    coverage,
                    fail_fast: false,
                    jobs: None,
                    mutate,
                };
                let all_rep = verify_with_options(Request::AllFunctions, opts, Err("no repo".to_owned()), &tools);
                prop_assert_eq!(&all_rep["scope_request"]["kind"], "all-functions");
                let diff_rep = verify_with_options(Request::Diff(Some(&name)), opts, Err("no repo".to_owned()), &tools);
                prop_assert_eq!(&diff_rep["selection"], name.as_str());
                let fn_rep = verify_with_options(
                    Request::Function { file: "src/lib.rs", identity: &name },
                    opts,
                    Err("no repo".to_owned()),
                    &tools,
                );
                prop_assert_eq!(&fn_rep["scope_request"]["function"], name.as_str());
            }
        }
    }
    mod verify {
        use proptest::prelude::*;
        use proptest::test_runner::FileFailurePersistence;
        proptest! {
            #![proptest_config(ProptestConfig { cases: 2, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
            #[test]
            fn retains_the_exact_source_and_verdict(name in "item_[a-z]{1,6}") {
                for closed in [true,false] {
                    let checked=super::super::test_support::named_request(&name,closed);
                    prop_assert!(checked.is_ok(),"{checked:#?}");
                }
            }
        }
    }
    mod run {
        use super::super::{git_command, regression_paths, test_support};
        use proptest::prelude::*;
        use proptest::test_runner::FileFailurePersistence;
        use std::{fs, path::PathBuf};

        proptest! {
            #![proptest_config(ProptestConfig { cases: 2, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
            #[test]
            fn checks_the_effective_binding_for_each_type(name in "Local[A-Z][a-z]{1,5}") {
                let checked = test_support::nominal_changes(&name);
                prop_assert!(checked.is_ok(), "{checked:#?}");
            }

            #[test]
            fn binds_declarations_for_each_generated_owner(
                suffix in "[a-z]{1,8}", verified_first in any::<bool>(), invalid in 128..=u8::MAX
            ) {
                let outcome = test_support::declarations(&format!("read_{suffix}"), verified_first, invalid);
                prop_assert!(outcome.is_ok(), "{outcome:#?}");
            }

            #[test]
            fn qualifies_multi_hop_module_routers_for_each_name(name in "hop_[a-z]{1,6}") {
                let outcome = test_support::nested_module_routers(&name);
                prop_assert!(outcome.is_ok(), "{outcome:#?}");
            }

            #[test]
            fn projects_nested_regression_paths(directory in "[a-z]{1,8}", name in "[a-z]{1,8}") {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path().canonicalize()?;
                prop_assert!(git_command(&root).arg("init").output()?.status.success());
                fs::create_dir_all(root.join(format!("src/{directory}")))?;
                fs::write(root.join(format!("src/{directory}/{name}.rs")), "")?;
                let project = serde_json::json!({
                    "workspace_members": ["root"],
                    "packages": [{"id": "root", "manifest_path": root.join("Cargo.toml"), "targets": []}]
                });
                let paths = regression_paths(&root, &project)
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let mut expected = [
                    PathBuf::from("proptest-regressions/lib.txt"),
                    PathBuf::from(format!("proptest-regressions/{directory}/{name}.txt")),
                ];
                expected.sort();
                prop_assert_eq!(paths, expected);
                fs::create_dir_all(root.join(format!("custom/{directory}")))?;
                fs::write(root.join("custom/lib.rs"), "")?;
                fs::write(root.join(format!("custom/{directory}/alt_{name}.rs")), "")?;
                fs::write(root.join("build.rs"), "")?;
                fs::write(root.join("demo.rs"), "")?;
                let custom_project = serde_json::json!({
                    "workspace_members": ["root"],
                    "packages": [{
                        "id": "root",
                        "manifest_path": root.join("Cargo.toml"),
                        "features": {"default": [], "fuzz": []},
                        "targets": [
                            {"kind": ["lib"], "src_path": root.join("src/../custom/lib.rs")},
                            {"kind": ["custom-build"], "src_path": root.join("build.rs")},
                            {"kind": ["bin"], "src_path": root.join("demo.rs"), "required-features": ["fuzz"], "test": false},
                        ],
                    }]
                });
                let custom_paths = regression_paths(&root, &custom_project)
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                let expected_custom =
                    PathBuf::from(format!("proptest-regressions/{directory}/alt_{name}.txt"));
                let unexpected_sibling = PathBuf::from(format!(
                    "custom/{directory}/alt_{name}.proptest-regressions"
                ));
                prop_assert!(custom_paths.contains(&expected_custom));
                prop_assert!(!custom_paths.contains(&PathBuf::from("build.proptest-regressions")));
                prop_assert!(!custom_paths.contains(&PathBuf::from("demo.proptest-regressions")));
                prop_assert!(!custom_paths.contains(&unexpected_sibling));
            }

            #[test]
            fn checks_file_presence_and_nominal_drift(input in prop_oneof![
                4 => Just(("lib".to_owned(), None)),
                1 => ("[a-z][a-z0-9_]{0,14}", "[A-Z][a-zA-Z0-9]{0,14}".prop_map(|suffix| Some(format!("Record{suffix}")))),
            ]) {
                let (path, record) = input;
                let result = test_support::nominal_presence(&path, record.as_deref());
                prop_assert!(result.is_ok(), "{result:#?}");
            }

        }

        proptest! {
            // Each generated case builds and runs RTI in scratch repositories.
            #![proptest_config(ProptestConfig { cases: 2, max_shrink_iters: 0, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]

            #[test]
            fn evidence_is_attributed_to_the_working_function(
                suffix in "[a-z]{1,8}", threshold in any::<u8>(),
            ) {
                for closed in [true, false] {
                    let result = test_support::campaign(&format!("read_{suffix}"), threshold, closed);
                    prop_assert!(result.is_ok(), "{result:#?}");
                }
            }
        }
    }
}
