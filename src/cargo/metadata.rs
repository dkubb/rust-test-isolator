//! Cargo metadata acquisition (ARCHITECTURE Section 7.1).
//!
//! `cargo metadata --format-version 1 --no-deps` supplies the
//! workspace's packages, their targets, and each target's root source
//! file. This adapter is the impure half of the module index: it turns
//! that document into the validated target list the pure index relates
//! paths against, and nothing else.
//!
//! Only the two target kinds that carry production functions are
//! retained. A test, bench, example, or build-script target declares
//! no verifiable function, so it is dropped rather than refused —
//! keeping it would force every later stage to re-decide the same
//! question.
//!
//! Root paths are made repository-relative here, because every path in
//! the model is relative to the repository root. A target rooted
//! outside the repository is refused rather than silently skipped: it
//! would mean the workspace under test is not the checkout the
//! invocation recorded.
//!
//! Effective cfg and feature resolution is deliberately not inferred from
//! this document. Discovery asks Cargo to drive rustc for each retained target
//! and reads the compiler-visible cfg set instead.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible acquisition is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the acquisition pipeline from document to module index"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "each acquisition step is one named single-call helper so the rules stay reviewable"
    )
)]
use crate::cargo::{self, ModuleIndex, SourceTarget};
use crate::failure::FailureClass;
use crate::model::function::{self, CargoTarget, PackageName, TargetKind, TargetName};
use crate::model::repository::RepositoryPath;
use crate::process::{
    self, Cancellation, CancelledChild, ChildExecution, ChildRequest, ChildResult, Completion,
    Executor, StdoutCapture, execute_cancellable,
};
use core::error;
use core::fmt;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The program the metadata query runs through.
pub const PROGRAM: &str = "cargo";

/// The metadata format this adapter accepts.
pub const FORMAT_VERSION: &str = "1";

/// The target kinds of a package's production library.
pub const LIBRARY_KINDS: [&str; 6] = ["lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"];

/// The target kind of a package's binary.
pub const BINARY_KIND: &str = "bin";

/// The feature Cargo enables when no feature flag is passed.
pub const DEFAULT_FEATURE: &str = "default";

/// The prefix of a feature entry that enables an optional dependency
/// rather than a feature of this package.
pub const DEPENDENCY_PREFIX: &str = "dep:";

/// The separator of a feature entry that enables a feature of another
/// package.
pub const FOREIGN_SEPARATOR: char = '/';

/// One completed metadata child paired with the exact later refusal.
///
/// The fields and constructor are private, so downstream crates can inspect
/// real observations but cannot manufacture one from unrelated values. The
/// underlying error is always an ordinary metadata refusal produced by the
/// private projection boundary; an observed failure cannot contain another
/// observed failure.
///
/// Downstream crates cannot fabricate completed-child evidence:
///
/// ```compile_fail
/// use rust_test_isolator::cargo::metadata::{Error, ObservedFailure};
/// use rust_test_isolator::process::{ChildRequest, ChildResult};
///
/// fn fabricate(
///     request: ChildRequest,
///     child: ChildResult,
///     source: Error,
/// ) -> ObservedFailure {
///     ObservedFailure {
///         request,
///         child,
///         source: Box::new(source),
///     }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedFailure {
    /// The exact request admitted to the child-process boundary.
    request: ChildRequest,
    /// The constructively reaped child's bounded result.
    child: ChildResult,
    /// The exact metadata refusal observed after completion.
    source: Box<Error>,
}

impl ObservedFailure {
    /// Binds one naturally completed child to its later projection refusal.
    fn new(request: ChildRequest, child: ChildResult, source: Error) -> Self {
        Self {
            request,
            child,
            source: Box::new(source),
        }
    }

    /// The exact request admitted to the child-process boundary.
    #[inline]
    #[must_use]
    pub const fn request(&self) -> &ChildRequest {
        &self.request
    }

    /// The constructively reaped child's bounded result.
    #[inline]
    #[must_use]
    pub const fn child(&self) -> &ChildResult {
        &self.child
    }

    /// The exact ordinary metadata refusal observed after completion.
    #[inline]
    #[must_use]
    pub const fn underlying(&self) -> &Error {
        &self.source
    }

    /// Consumes the carrier for the pipeline's exact evidence projection.
    #[inline]
    pub(crate) fn into_parts(self) -> (ChildRequest, ChildResult, Error) {
        (self.request, self.child, *self.source)
    }
}

impl fmt::Display for ObservedFailure {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.source)
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for ObservedFailure {
    #[inline]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// One failure while acquiring workspace metadata.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the acquisition refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The metadata child could not run.
    Child {
        /// The underlying process failure.
        source: process::Error,
    },
    /// The metadata query exited unsuccessfully.
    Failed {
        /// The runner's captured diagnostics.
        detail: String,
    },
    /// The metadata document exceeded its bounded stdout capture.
    Truncated {
        /// The maximum retained byte count.
        limit: usize,
        /// The exact byte count the child produced.
        total: u64,
    },
    /// The document did not match the accepted format.
    Schema {
        /// The rendered deserialization failure.
        detail: String,
    },
    /// A reported name lies outside the validated model grammar.
    Identity {
        /// The component that could not be parsed.
        component: String,
        /// The underlying model failure.
        source: function::Error,
    },
    /// A target's root source file lies outside the repository.
    ForeignRoot {
        /// The refused root path.
        root: String,
    },
    /// A feature entry names a feature the package does not declare,
    /// so the effective feature set cannot be resolved.
    UnresolvableFeature {
        /// The package whose table is unresolvable.
        package: String,
        /// The feature that enables the unknown entry.
        feature: String,
        /// The unknown entry.
        entry: String,
    },
    /// The acquired targets do not form a usable module index.
    Index {
        /// The underlying workspace failure.
        source: cargo::Error,
    },
    /// A child completed before metadata projection refused.
    Observed {
        /// The inseparable request, result, and ordinary refusal.
        failure: Box<ObservedFailure>,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Child { source } => source.class(),
            Self::Index { source } => source.class(),
            Self::Observed { failure } => failure.underlying().class(),
            Self::Failed { .. } | Self::Truncated { .. } | Self::Schema { .. } => {
                FailureClass::Tooling
            }
            Self::Identity { .. } | Self::ForeignRoot { .. } | Self::UnresolvableFeature { .. } => {
                FailureClass::Discovery
            }
        }
    }

    /// Consumes an observed refusal without weakening ordinary failures into
    /// optional evidence.
    #[inline]
    pub(crate) fn into_observed(self) -> Result<ObservedFailure, Self> {
        match self {
            Self::Observed { failure } => Ok(*failure),
            source @ (Self::Child { .. }
            | Self::Failed { .. }
            | Self::Truncated { .. }
            | Self::Schema { .. }
            | Self::Identity { .. }
            | Self::ForeignRoot { .. }
            | Self::UnresolvableFeature { .. }
            | Self::Index { .. }) => Err(source),
        }
    }

    /// Attaches exact completed-child evidence to one projection refusal.
    fn observed(request: ChildRequest, child: ChildResult, source: Self) -> Self {
        Self::Observed {
            failure: Box::new(ObservedFailure::new(request, child, source)),
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Child { source } => write!(f, "{source}"),
            Self::Failed { detail } => write!(f, "cargo metadata failed: {detail}"),
            Self::Truncated { limit, total } => write!(
                f,
                "cargo metadata stdout exceeded its capture bound of {limit} bytes: produced {total} bytes"
            ),
            Self::Schema { detail } => {
                write!(f, "cargo metadata returned an unusable document: {detail}")
            }
            Self::Identity { component, source } => {
                write!(f, "cargo metadata names an unusable {component}: {source}")
            }
            Self::ForeignRoot { root } => {
                write!(f, "the target root {root} lies outside the repository")
            }
            Self::Index { source } => write!(f, "{source}"),
            Self::UnresolvableFeature {
                package,
                feature,
                entry,
            } => write!(
                f,
                "package {package} enables the unknown entry {entry} through feature {feature}"
            ),
            Self::Observed { failure } => write!(f, "{failure}"),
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
            Self::Child { source } => Some(source),
            Self::Identity { source, .. } => Some(source),
            Self::Index { source } => Some(source),
            Self::Observed { failure } => Some(failure.as_ref()),
            Self::Failed { .. }
            | Self::Truncated { .. }
            | Self::Schema { .. }
            | Self::ForeignRoot { .. }
            | Self::UnresolvableFeature { .. } => None,
        }
    }
}

impl From<process::Error> for Error {
    #[inline]
    fn from(source: process::Error) -> Self {
        Self::Child { source }
    }
}

impl From<cargo::Error> for Error {
    #[inline]
    fn from(source: cargo::Error) -> Self {
        Self::Index { source }
    }
}

/// One raw metadata document, retaining only the fields the module
/// index needs.
#[derive(Debug, Deserialize)]
struct RawMetadata {
    /// The workspace's packages; `--no-deps` limits this to members.
    packages: Vec<RawPackage>,
    /// The package IDs Cargo builds by default from the workspace root.
    #[serde(default)]
    workspace_default_members: Option<Vec<String>>,
}

/// One raw package.
#[derive(Debug, Deserialize)]
struct RawPackage {
    /// Cargo's opaque package identity used by workspace membership lists.
    #[serde(default)]
    id: Option<String>,
    /// The package name.
    name: String,
    /// The package's compilation targets.
    targets: Vec<RawTarget>,
    /// The package's feature table, absent in a document that
    /// declares none.
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
}

/// One raw compilation target.
#[derive(Debug, Deserialize)]
struct RawTarget {
    /// The target name.
    name: String,
    /// The target's declared kinds.
    kind: Vec<String>,
    /// The absolute path of the target's root source file.
    src_path: String,
    /// Features that Cargo requires before it enables this target.
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

/// The argument vector the metadata query issues.
#[inline]
#[must_use]
pub fn arguments() -> Vec<String> {
    vec![
        "metadata".to_owned(),
        "--format-version".to_owned(),
        FORMAT_VERSION.to_owned(),
        "--no-deps".to_owned(),
    ]
}

/// The workspace context one metadata query supplies.
#[expect(
    clippy::exhaustive_structs,
    reason = "the context is exactly the module index: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceContext {
    /// The relation from source paths to targets and modules.
    pub index: ModuleIndex,
    /// Production targets belonging to Cargo's default workspace members.
    pub default_targets: Vec<SourceTarget>,
}

/// Acquires the workspace's module index.
///
/// `workspace` is the directory the query runs in and `root` is the
/// canonical repository root every reported path is made relative to.
///
/// # Errors
///
/// Returns a refusal when the child cannot run, the query fails, the
/// document is unusable, a name lies outside the validated grammar, a
/// target is rooted outside the repository, or the acquired targets do not
/// form a usable index.
#[inline]
pub fn acquire(
    executor: &dyn Executor,
    workspace: &Path,
    root: &Path,
) -> Result<WorkspaceContext, Error> {
    let request = request(workspace, Vec::new());
    let result = executor.execute(&request)?;
    project(&result, root).map_err(|source| Error::observed(request, result, source))
}

/// Acquires metadata under the invocation's exact cancellation authority.
///
/// # Errors
///
/// Returns the same process and metadata refusals as [`acquire`]. Accepted
/// cancellation retains its exact pre-start or reaped child evidence and
/// performs no metadata parsing.
#[inline]
pub(crate) fn acquire_cancellable(
    executor: &dyn Executor,
    workspace: &Path,
    root: &Path,
    environment: Vec<(String, String)>,
    cancellation: &Cancellation,
) -> Result<ChildExecution<WorkspaceContext, CancelledChild>, Error> {
    let request = request(workspace, environment);
    match execute_cancellable(executor, &request, cancellation)? {
        ChildExecution::Completed(result) => project(&result, root)
            .map(ChildExecution::Completed)
            .map_err(|source| Error::observed(request, result, source)),
        ChildExecution::Cancelled(cancelled) => Ok(ChildExecution::Cancelled(cancelled)),
    }
}

/// Constructs the sole pinned cargo metadata request.
fn request(workspace: &Path, environment: Vec<(String, String)>) -> ChildRequest {
    ChildRequest {
        program: PROGRAM.to_owned(),
        arguments: arguments(),
        directory: workspace.to_path_buf(),
        environment,
        stdout_capture: StdoutCapture::Diagnostic,
    }
}

/// Projects one naturally completed metadata child into workspace context.
fn project(result: &ChildResult, root: &Path) -> Result<WorkspaceContext, Error> {
    if matches!(result.completion, Completion::Failed { .. }) {
        return Err(Error::Failed {
            detail: result.observation.stderr().retained().to_owned(),
        });
    }
    let stdout = result.observation.stdout();
    if stdout.is_truncated() {
        return Err(Error::Truncated {
            limit: StdoutCapture::Diagnostic.limit(),
            total: stdout.total_bytes(),
        });
    }
    let document = stdout.retained();
    let _effective_features = features(document)?;
    Ok(WorkspaceContext {
        index: ModuleIndex::new(parse(document, root)?)?,
        default_targets: parse_default_targets(document, root)?,
    })
}

/// The effective feature set of every package the document declares.
///
/// # Errors
///
/// Returns an error when the document is unusable, a package name lies
/// outside the validated grammar, or a feature entry names a feature
/// the package does not declare.
#[inline]
pub fn features(document: &str) -> Result<BTreeMap<PackageName, Vec<String>>, Error> {
    let raw: RawMetadata = serde_json::from_str(document).map_err(|source| Error::Schema {
        detail: source.to_string(),
    })?;
    let mut resolved: BTreeMap<PackageName, Vec<String>> = BTreeMap::new();
    for package in &raw.packages {
        resolved.insert(package_name(&package.name)?, enabled(package)?);
    }
    Ok(resolved)
}

/// The features Cargo enables for one package when no feature flag is
/// passed: `default` and its transitive closure over the package's own
/// features.
fn enabled(package: &RawPackage) -> Result<Vec<String>, Error> {
    let mut selected: BTreeSet<String> = BTreeSet::new();
    let mut pending: Vec<(&str, &[String])> = Vec::new();
    if let Some(entries) = package.features.get(DEFAULT_FEATURE) {
        pending.push((DEFAULT_FEATURE, entries));
    }
    while let Some((feature, entries)) = pending.pop() {
        if !selected.insert(feature.to_owned()) {
            continue;
        }
        for entry in entries {
            if entry.starts_with(DEPENDENCY_PREFIX) || entry.contains(FOREIGN_SEPARATOR) {
                continue;
            }
            let Some(nested) = package.features.get(entry) else {
                return Err(Error::UnresolvableFeature {
                    package: package.name.clone(),
                    feature: feature.to_owned(),
                    entry: entry.clone(),
                });
            };
            pending.push((entry, nested));
        }
    }
    Ok(selected.into_iter().collect())
}

/// The source targets one metadata document declares.
///
/// # Errors
///
/// Returns an error when the document is unusable, a name lies outside
/// the validated grammar, or a target is rooted outside the
/// repository.
#[inline]
pub fn parse(document: &str, root: &Path) -> Result<Vec<SourceTarget>, Error> {
    let raw: RawMetadata = serde_json::from_str(document).map_err(|source| Error::Schema {
        detail: source.to_string(),
    })?;
    let mut targets: Vec<SourceTarget> = Vec::new();
    for package in &raw.packages {
        let enabled: BTreeSet<String> = enabled(package)?.into_iter().collect();
        for target in &package.targets {
            let Some(kind) = supported_kind(&target.kind) else {
                continue;
            };
            if !target
                .required_features
                .iter()
                .all(|feature| enabled.contains(feature))
            {
                continue;
            }
            targets.push(SourceTarget {
                target: CargoTarget {
                    package: package_name(&package.name)?,
                    name: target_name(&target.name)?,
                    kind,
                },
                root: relative(&target.src_path, root)?,
            });
        }
    }
    Ok(targets)
}

/// The production targets belonging to Cargo's default workspace members.
fn parse_default_targets(document: &str, root: &Path) -> Result<Vec<SourceTarget>, Error> {
    let raw: RawMetadata = serde_json::from_str(document).map_err(|source| Error::Schema {
        detail: source.to_string(),
    })?;
    let Some(workspace_default_members) = &raw.workspace_default_members else {
        return parse(document, root);
    };
    let default_members = workspace_default_members.iter().collect::<BTreeSet<_>>();
    let mut resolved_members = BTreeSet::new();
    let mut targets = Vec::new();
    for package in &raw.packages {
        let id = package.id.as_ref().ok_or_else(|| Error::Schema {
            detail: format!(
                "package {} has no id beside workspace_default_members",
                package.name
            ),
        })?;
        if !default_members.contains(id) {
            continue;
        }
        resolved_members.insert(id);
        let enabled: BTreeSet<String> = enabled(package)?.into_iter().collect();
        for target in &package.targets {
            let Some(kind) = supported_kind(&target.kind) else {
                continue;
            };
            if target
                .required_features
                .iter()
                .all(|feature| enabled.contains(feature))
            {
                targets.push(SourceTarget {
                    target: CargoTarget {
                        package: package_name(&package.name)?,
                        name: target_name(&target.name)?,
                        kind,
                    },
                    root: relative(&target.src_path, root)?,
                });
            }
        }
    }
    if let Some(unresolved) = default_members.difference(&resolved_members).next() {
        return Err(Error::Schema {
            detail: format!("workspace default member {unresolved} names no package"),
        });
    }
    Ok(targets)
}

/// The supported target kind one declaration names, or `None` for a
/// target that carries no production function.
fn supported_kind(kinds: &[String]) -> Option<TargetKind> {
    for kind in kinds {
        if LIBRARY_KINDS.contains(&kind.as_str()) {
            return Some(TargetKind::Library);
        }
        if kind == BINARY_KIND {
            return Some(TargetKind::Binary);
        }
    }
    None
}

/// One validated package name.
fn package_name(text: &str) -> Result<PackageName, Error> {
    PackageName::parse(text).map_err(|source| Error::Identity {
        component: format!("package name {text}"),
        source,
    })
}

/// One validated target name.
fn target_name(text: &str) -> Result<TargetName, Error> {
    TargetName::parse(text).map_err(|source| Error::Identity {
        component: format!("target name {text}"),
        source,
    })
}

/// One absolute source path, made repository-relative.
fn relative(source: &str, root: &Path) -> Result<RepositoryPath, Error> {
    let foreign = || Error::ForeignRoot {
        root: source.to_owned(),
    };
    let path = Path::new(source);
    let stripped = path.strip_prefix(root).map_err(|_error| foreign())?;
    RepositoryPath::parse(stripped.to_string_lossy().as_ref()).map_err(|_error| foreign())
}

#[cfg(test)]
/// Metadata tests: the targets one document declares, the kinds it
/// drops, and the refusals an unusable document earns, grouped by
/// contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    mod boundary_contract {
        use crate::cargo::{self, metadata::Error};
        use crate::failure::FailureClass;
        use crate::model::function;
        use crate::process;
        use core::error::Error as _;

        #[test]
        fn errors_retain_their_classes_sources_and_renderings() {
            let errors = [
                Error::from(process::Error::Spawn {
                    command: "cargo metadata".to_owned(),
                    detail: "absent".to_owned(),
                }),
                Error::Failed {
                    detail: "failed".to_owned(),
                },
                Error::Truncated {
                    limit: 0x8000,
                    total: 0x8001,
                },
                Error::Schema {
                    detail: "invalid JSON".to_owned(),
                },
                Error::Identity {
                    component: "package name".to_owned(),
                    source: function::Error::Empty {
                        domain: "package name",
                    },
                },
                Error::ForeignRoot {
                    root: "/elsewhere/src/lib.rs".to_owned(),
                },
                Error::UnresolvableFeature {
                    package: "alpha".to_owned(),
                    feature: "default".to_owned(),
                    entry: "absent".to_owned(),
                },
                Error::from(cargo::Error::DuplicateTarget {
                    target: "alpha::alpha(lib)".to_owned(),
                }),
            ];
            let classes = [
                FailureClass::Tooling,
                FailureClass::Tooling,
                FailureClass::Tooling,
                FailureClass::Tooling,
                FailureClass::Discovery,
                FailureClass::Discovery,
                FailureClass::Discovery,
                FailureClass::Discovery,
            ];
            for (position, (error, class)) in errors.into_iter().zip(classes).enumerate() {
                assert_eq!(error.class(), class);
                assert_eq!(error.source().is_some(), matches!(position, 0 | 4 | 7));
                assert!(!error.to_string().is_empty());
            }
        }
    }

    mod parse {
        use crate::cargo::metadata::{Error, parse, parse_default_targets};
        use crate::model::function::TargetKind;
        use std::path::Path;

        /// A document declaring one library and one binary target.
        const WORKSPACE: &str = r#"{"packages":[
            {"name":"alpha","targets":[
              {"name":"alpha","kind":["lib"],"src_path":"/repo/alpha/src/lib.rs"},
              {"name":"tool","kind":["bin"],"src_path":"/repo/alpha/src/bin/tool.rs"},
              {"name":"suite","kind":["test"],"src_path":"/repo/alpha/tests/suite.rs"}]}]}"#;

        #[test]
        fn retains_the_library_and_binary_targets() {
            let targets = parse(WORKSPACE, Path::new("/repo")).expect("the document must parse");

            let named: Vec<String> = targets
                .iter()
                .map(|found| found.target.name.to_string())
                .collect();

            assert_eq!(named, vec!["alpha".to_owned(), "tool".to_owned()]);
        }

        #[test]
        fn makes_every_root_repository_relative() {
            let targets = parse(WORKSPACE, Path::new("/repo")).expect("the document must parse");

            let roots: Vec<String> = targets.iter().map(|found| found.root.to_string()).collect();

            assert_eq!(
                roots,
                vec![
                    "alpha/src/lib.rs".to_owned(),
                    "alpha/src/bin/tool.rs".to_owned()
                ]
            );
        }

        #[test]
        fn reads_the_target_kind_from_the_declaration() {
            let targets = parse(WORKSPACE, Path::new("/repo")).expect("the document must parse");

            let kinds: Vec<TargetKind> = targets.iter().map(|found| found.target.kind).collect();

            assert_eq!(kinds, vec![TargetKind::Library, TargetKind::Binary]);
        }

        #[test]
        fn drops_a_target_that_carries_no_production_function() {
            let targets = parse(WORKSPACE, Path::new("/repo")).expect("the document must parse");

            let suite = targets
                .iter()
                .find(|found| found.target.name.text() == "suite");

            assert!(suite.is_none(), "a test target declares no contract");
        }

        #[test]
        fn identifies_only_default_workspace_member_targets_as_production() {
            let document = r#"{
                "workspace_default_members":["root-id"],
                "packages":[
                  {"id":"root-id","name":"alpha","targets":[
                    {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]},
                  {"id":"helper-id","name":"helper","targets":[
                    {"name":"helper","kind":["lib"],"src_path":"/repo/helper/src/lib.rs"}]}
                ]}"#;

            let all = parse(document, Path::new("/repo")).expect("all targets must parse");
            let defaults = parse_default_targets(document, Path::new("/repo"))
                .expect("default targets must parse");

            assert_eq!(all.len(), 2);
            assert_eq!(defaults.len(), 1);
            assert_eq!(
                defaults
                    .first()
                    .expect("one default target must exist")
                    .target
                    .package
                    .text(),
                "alpha"
            );
        }

        #[test]
        fn treats_every_target_as_default_when_cargo_omits_default_members() {
            let defaults = parse_default_targets(WORKSPACE, Path::new("/repo"))
                .expect("all targets must be default without an explicit subset");

            assert_eq!(
                defaults,
                parse(WORKSPACE, Path::new("/repo")).expect("all targets must parse")
            );
        }

        #[test]
        fn refuses_malformed_default_member_metadata() {
            let error = parse_default_targets("{}", Path::new("/repo"))
                .expect_err("a malformed metadata document must refuse");

            assert!(matches!(error, Error::Schema { .. }));
        }

        #[test]
        fn skips_unsupported_and_feature_disabled_default_targets() {
            let document = r#"{
                "workspace_default_members":["root-id"],
                "packages":[{"id":"root-id","name":"alpha","targets":[
                    {"name":"suite","kind":["test"],"src_path":"/repo/tests/suite.rs"},
                    {"name":"tool","kind":["bin"],"src_path":"/repo/src/main.rs",
                     "required-features":["extra"]}]}]
            }"#;

            let defaults = parse_default_targets(document, Path::new("/repo"))
                .expect("unsupported and disabled targets must be skipped");

            assert!(defaults.is_empty());
        }

        #[test]
        fn refuses_an_unresolvable_default_member_feature() {
            let document = r#"{
                "workspace_default_members":["root-id"],
                "packages":[{"id":"root-id","name":"alpha","features":{"default":["absent"]},
                    "targets":[]}]
            }"#;

            let error = parse_default_targets(document, Path::new("/repo"))
                .expect_err("an unresolvable feature must refuse");

            assert!(matches!(error, Error::UnresolvableFeature { .. }));
        }

        #[test]
        fn refuses_an_invalid_default_member_package_name() {
            let document = r#"{
                "workspace_default_members":["root-id"],
                "packages":[{"id":"root-id","name":"9alpha","targets":[
                    {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]
            }"#;

            let error = parse_default_targets(document, Path::new("/repo"))
                .expect_err("an invalid package name must refuse");

            assert!(matches!(error, Error::Identity { .. }));
        }

        #[test]
        fn refuses_an_invalid_default_member_target_name() {
            let document = r#"{
                "workspace_default_members":["root-id"],
                "packages":[{"id":"root-id","name":"alpha","targets":[
                    {"name":"9alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]
            }"#;

            let error = parse_default_targets(document, Path::new("/repo"))
                .expect_err("an invalid target name must refuse");

            assert!(matches!(error, Error::Identity { .. }));
        }

        #[test]
        fn refuses_a_default_member_target_outside_the_repository() {
            let document = r#"{
                "workspace_default_members":["root-id"],
                "packages":[{"id":"root-id","name":"alpha","targets":[
                    {"name":"alpha","kind":["lib"],"src_path":"/elsewhere/src/lib.rs"}]}]
            }"#;

            let error = parse_default_targets(document, Path::new("/repo"))
                .expect_err("a foreign target root must refuse");

            assert!(matches!(error, Error::ForeignRoot { .. }));
        }

        #[test]
        fn refuses_a_package_without_an_id_beside_default_members() {
            let document = r#"{
                "workspace_default_members":["root-id"],
                "packages":[{"name":"alpha","targets":[
                    {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]
            }"#;

            let error = parse_default_targets(document, Path::new("/repo"))
                .expect_err("default-member filtering requires exact package identities");

            assert_eq!(
                error.to_string(),
                "cargo metadata returned an unusable document: package alpha has no id beside workspace_default_members"
            );
        }

        #[test]
        fn refuses_a_default_member_that_names_no_package() {
            let document = r#"{
                "workspace_default_members":["missing-id"],
                "packages":[{"id":"root-id","name":"alpha","targets":[
                    {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]
            }"#;

            let error = parse_default_targets(document, Path::new("/repo"))
                .expect_err("every default-member identity must resolve");

            assert_eq!(
                error.to_string(),
                "cargo metadata returned an unusable document: workspace default member missing-id names no package"
            );
        }

        #[test]
        fn retains_every_production_library_crate_type() {
            let document = r#"{"packages":[{"name":"alpha","targets":[
                {"name":"dynamic","kind":["dylib"],"src_path":"/repo/src/dynamic.rs"},
                {"name":"foreign","kind":["cdylib"],"src_path":"/repo/src/foreign.rs"},
                {"name":"static","kind":["staticlib"],"src_path":"/repo/src/static.rs"},
                {"name":"mixed","kind":["rlib","cdylib","staticlib"],
                 "src_path":"/repo/src/mixed.rs"}]}]}"#;

            let targets = parse(document, Path::new("/repo")).expect("the document must parse");
            let observed: Vec<(&str, TargetKind)> = targets
                .iter()
                .map(|target| (target.target.name.text(), target.target.kind))
                .collect();

            assert_eq!(
                observed,
                vec![
                    ("dynamic", TargetKind::Library),
                    ("foreign", TargetKind::Library),
                    ("static", TargetKind::Library),
                    ("mixed", TargetKind::Library),
                ]
            );
        }

        #[test]
        fn retains_only_targets_whose_required_features_are_enabled_by_default() {
            let document = r#"{"packages":[{"name":"alpha","features":{
                "default":["enabled"],"enabled":["transitive"],"transitive":[],
                "disabled":[]},"targets":[
                {"name":"always","kind":["bin"],"src_path":"/repo/src/bin/always.rs"},
                {"name":"empty","kind":["bin"],"src_path":"/repo/src/bin/empty.rs",
                 "required-features":[]},
                {"name":"active","kind":["bin"],"src_path":"/repo/src/bin/active.rs",
                 "required-features":["transitive"]},
                {"name":"inactive","kind":["bin"],"src_path":"/repo/src/bin/inactive.rs",
                 "required-features":["disabled"]},
                {"name":"mixed","kind":["bin"],"src_path":"/repo/src/bin/mixed.rs",
                 "required-features":["transitive","disabled"]},
                {"name":"missing","kind":["bin"],"src_path":"/repo/src/bin/missing.rs",
                 "required-features":["missing"]},
                {"name":"dependency","kind":["bin"],"src_path":"/repo/src/bin/dependency.rs",
                 "required-features":["dep:serde"]},
                {"name":"foreign","kind":["bin"],"src_path":"/repo/src/bin/foreign.rs",
                 "required-features":["serde/derive"]}]}]}"#;

            let targets = parse(document, Path::new("/repo")).expect("the document must parse");
            let names: Vec<&str> = targets
                .iter()
                .map(|target| target.target.name.text())
                .collect();

            assert_eq!(names, vec!["always", "empty", "active"]);
        }

        #[test]
        fn refuses_an_unresolvable_default_feature_before_filtering_targets() {
            let document = r#"{"packages":[{"name":"alpha","features":{
                "default":["missing"]},"targets":[
                {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]}"#;

            let error = parse(document, Path::new("/repo"))
                .expect_err("an invalid default-feature graph must refuse");

            assert!(matches!(error, Error::UnresolvableFeature { .. }));
        }

        #[test]
        fn refuses_a_target_rooted_outside_the_repository() {
            let outside = r#"{"packages":[{"name":"alpha","targets":[
                {"name":"alpha","kind":["lib"],"src_path":"/elsewhere/src/lib.rs"}]}]}"#;

            let error =
                parse(outside, Path::new("/repo")).expect_err("a foreign root must fail closed");

            assert!(
                error.to_string().contains("outside the repository"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_document_outside_the_accepted_format() {
            let error =
                parse("{}", Path::new("/repo")).expect_err("a foreign document must refuse");

            assert!(
                error.to_string().contains("unusable document"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_package_name_outside_the_validated_grammar() {
            let invalid = r#"{"packages":[{"name":"9alpha","targets":[
                {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]}"#;

            let error =
                parse(invalid, Path::new("/repo")).expect_err("an unusable name must fail closed");

            assert!(
                error.to_string().contains("unusable package name"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_target_name_outside_the_validated_grammar() {
            let invalid = r#"{"packages":[{"name":"alpha","targets":[
                {"name":"9alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]}"#;

            let error =
                parse(invalid, Path::new("/repo")).expect_err("an unusable name must fail closed");

            assert!(
                error.to_string().contains("unusable target name"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_root_that_is_not_a_repository_path() {
            let invalid = r#"{"packages":[{"name":"alpha","targets":[
                {"name":"alpha","kind":["lib"],"src_path":"/repo"}]}]}"#;

            let error = parse(invalid, Path::new("/repo"))
                .expect_err("an empty relative root must fail closed");

            assert!(matches!(error, Error::ForeignRoot { .. }));
        }
    }

    mod features {
        use crate::cargo::metadata::{Error, features};
        use crate::model::function::PackageName;

        /// The effective feature set of the named package.
        fn enabled(document: &str, package: &str) -> Vec<String> {
            let named = PackageName::parse(package).expect("the package must parse");
            features(document)
                .expect("the document must parse")
                .remove(&named)
                .expect("the package must appear")
        }

        #[test]
        fn enables_the_default_feature_and_its_closure() {
            let document = r#"{"packages":[{"name":"alpha","targets":[],
                "features":{"default":["extra"],"extra":["deep"],"deep":[]}}]}"#;

            let selected = enabled(document, "alpha");

            assert_eq!(
                selected,
                vec!["deep".to_owned(), "default".to_owned(), "extra".to_owned()]
            );
        }

        #[test]
        fn enables_nothing_when_no_default_feature_is_declared() {
            let document = r#"{"packages":[{"name":"alpha","targets":[],
                "features":{"extra":[]}}]}"#;

            let selected = enabled(document, "alpha");

            assert_eq!(selected, Vec::<String>::new());
        }

        #[test]
        fn enables_nothing_for_a_package_with_no_feature_table() {
            let document = r#"{"packages":[{"name":"alpha","targets":[]}]}"#;

            let selected = enabled(document, "alpha");

            assert_eq!(selected, Vec::<String>::new());
        }

        #[test]
        fn skips_entries_that_name_another_packages_surface() {
            let document = r#"{"packages":[{"name":"alpha","targets":[],
                "features":{"default":["dep:serde","serde/derive","extra"],"extra":[]}}]}"#;

            let selected = enabled(document, "alpha");

            assert_eq!(selected, vec!["default".to_owned(), "extra".to_owned()]);
        }

        #[test]
        fn refuses_an_entry_the_package_does_not_declare() {
            let document = r#"{"packages":[{"name":"alpha","targets":[],
                "features":{"default":["absent"]}}]}"#;

            let error = features(document).expect_err("an unresolvable entry must refuse");

            assert!(
                error.to_string().contains("unknown entry absent"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_document_outside_the_accepted_format() {
            let error = features("{}").expect_err("a foreign document must refuse");

            assert!(matches!(error, Error::Schema { .. }));
        }

        #[test]
        fn refuses_a_package_name_outside_the_validated_grammar() {
            let document = r#"{"packages":[{"name":"9alpha","targets":[]}]}"#;

            let error = features(document).expect_err("an unusable name must fail closed");

            assert!(matches!(error, Error::Identity { .. }));
        }

        #[test]
        fn terminates_a_cyclic_feature_closure() {
            let document = r#"{"packages":[{"name":"alpha","targets":[],
                "features":{"default":["extra"],"extra":["default"]}}]}"#;

            let selected = enabled(document, "alpha");

            assert_eq!(selected, vec!["default".to_owned(), "extra".to_owned()]);
        }

        #[test]
        fn resolves_every_package_in_the_workspace() {
            let document = r#"{"packages":[
                {"name":"alpha","targets":[],"features":{"default":["extra"],"extra":[]}},
                {"name":"beta","targets":[],"features":{}}]}"#;

            let resolved = features(document).expect("the document must parse");

            assert_eq!(resolved.len(), 2);
        }
    }

    mod acquire {
        use crate::cargo::metadata::{ObservedFailure, acquire, acquire_cancellable};
        use crate::cargo::{self, metadata::Error as MetadataError};
        use crate::failure::FailureClass;
        use crate::model::function;
        use crate::model::repository::RepositoryPath;
        use crate::model::task::{Capture, FailedExit, Observation};
        use crate::process::{
            CancellableChildExecution, Cancellation, ChildExecution, ChildRequest, ChildResult,
            Completion, Error as ProcessError, Executor, StdoutCapture,
            default_execute_cancellable,
        };
        use core::cell::RefCell;
        use core::error::Error as _;
        use core::fmt;
        use core::num::NonZeroU8;
        use std::path::Path;

        /// An executor replaying one fixed child answer.
        struct Fixed {
            /// The answer the query returns.
            answer: Result<ChildResult, ProcessError>,
            /// Every request the adapter issued.
            requests: RefCell<Vec<ChildRequest>>,
        }

        impl Fixed {
            /// A successful metadata document.
            fn successful(document: &str) -> Self {
                Self::returning(Ok(child(document, "", Completion::Succeeded)))
            }

            /// One injected metadata answer.
            fn returning(answer: Result<ChildResult, ProcessError>) -> Self {
                Self {
                    answer,
                    requests: RefCell::new(Vec::new()),
                }
            }
        }

        impl fmt::Debug for Fixed {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Fixed")
            }
        }

        impl Executor for Fixed {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                self.requests.borrow_mut().push(request.clone());
                self.answer.clone()
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// One completed child with fixed captures.
        fn child(stdout: &str, stderr: &str, completion: Completion) -> ChildResult {
            let stdout_total = u64::try_from(stdout.len()).expect("stdout length must fit");
            child_with_total(stdout, stdout_total, stderr, completion)
        }

        /// One completed child with an explicit stdout total.
        fn child_with_total(
            stdout: &str,
            stdout_total: u64,
            stderr: &str,
            completion: Completion,
        ) -> ChildResult {
            let stderr_total = u64::try_from(stderr.len()).expect("stderr length must fit");
            ChildResult {
                completion,
                observation: Observation::captured(
                    Capture::new(stdout, stdout_total).expect("the fixture output must record"),
                    Capture::new(stderr, stderr_total)
                        .expect("the fixture diagnostics must record"),
                ),
            }
        }

        /// The exact metadata request expected from the adapter.
        fn metadata_request(environment: Vec<(String, String)>) -> ChildRequest {
            ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec![
                    "metadata".to_owned(),
                    "--format-version".to_owned(),
                    "1".to_owned(),
                    "--no-deps".to_owned(),
                ],
                directory: Path::new("/repo").to_path_buf(),
                environment,
                stdout_capture: StdoutCapture::Diagnostic,
            }
        }

        /// A document declaring one library target.
        const WORKSPACE: &str = r#"{"packages":[{"name":"alpha","targets":[
            {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]}"#;

        #[test]
        fn builds_an_index_that_locates_the_workspace_root() {
            let executor = Fixed::successful(WORKSPACE);

            let context = acquire(&executor, Path::new("/repo"), Path::new("/repo"))
                .expect("the metadata must build a context");

            let located = context
                .index
                .locate(&RepositoryPath::parse("src/lib.rs").expect("the path must parse"))
                .expect("the path must locate")
                .expect("the library must claim its root");
            assert!(located.module.is_root());
        }

        #[test]
        fn retains_the_default_target_inventory() {
            let document = r#"{
                "workspace_default_members":["root-id"],
                "packages":[{"id":"root-id","name":"alpha","targets":[
                    {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]
            }"#;
            let executor = Fixed::successful(document);

            let context = acquire(&executor, Path::new("/repo"), Path::new("/repo"))
                .expect("the metadata must build a context");

            assert_eq!(context.default_targets.len(), 1);
        }

        #[test]
        fn refuses_an_invalid_default_target_inventory() {
            let document = r#"{
                "workspace_default_members":["root-id"],
                "packages":[{"name":"alpha","targets":[
                    {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]
            }"#;
            let executor = Fixed::successful(document);

            let error = acquire(&executor, Path::new("/repo"), Path::new("/repo"))
                .expect_err("an unbound default member must refuse");

            assert!(matches!(error, MetadataError::Observed { .. }));
        }

        #[test]
        fn asks_cargo_for_the_pinned_metadata_format() {
            let executor = Fixed::successful(WORKSPACE);

            acquire(&executor, Path::new("/repo"), Path::new("/repo"))
                .expect("the metadata must build a context");

            let issued = executor
                .requests
                .borrow()
                .first()
                .map(|request| request.arguments.join(" "))
                .expect("one request must be issued");
            assert_eq!(issued, "metadata --format-version 1 --no-deps");
        }

        #[test]
        fn keeps_an_ordinary_acquisition_spawn_distinct_from_observed_failure() {
            let source = ProcessError::Spawn {
                command: "cargo metadata".to_owned(),
                detail: "injected".to_owned(),
            };
            let executor = Fixed::returning(Err(source.clone()));

            let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
            let expected = Some(MetadataError::Child { source });

            assert_eq!(result.err(), expected);
            assert_eq!(
                executor.requests.into_inner(),
                vec![metadata_request(Vec::new())]
            );
        }

        #[test]
        fn keeps_a_cancellable_spawn_distinct_from_observed_failure() {
            let source = ProcessError::Spawn {
                command: "cargo metadata".to_owned(),
                detail: "injected".to_owned(),
            };
            let executor = Fixed::returning(Err(source.clone()));

            let result = acquire_cancellable(
                &executor,
                Path::new("/repo"),
                Path::new("/repo"),
                Vec::new(),
                &Cancellation::new(),
            );
            let expected = Some(MetadataError::Child { source });

            assert_eq!(result.err(), expected);
            assert_eq!(
                executor.requests.into_inner(),
                vec![metadata_request(Vec::new())]
            );
        }

        #[test]
        fn retains_a_failed_exit_with_its_exact_completed_child() {
            let code = NonZeroU8::new(1).expect("one is non-zero");
            let completed = child(
                "",
                "metadata failed",
                Completion::Failed {
                    exit: FailedExit::Code { code },
                },
            );
            let executor = Fixed::returning(Ok(completed.clone()));

            let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
            let expected = Some(MetadataError::observed(
                metadata_request(Vec::new()),
                completed,
                MetadataError::Failed {
                    detail: "metadata failed".to_owned(),
                },
            ));

            assert_eq!(result.err(), expected);
        }

        #[test]
        fn exposes_every_exact_observed_failure_component() {
            let request = metadata_request(Vec::new());
            let completed = child("{}", "", Completion::Succeeded);
            let underlying = MetadataError::Schema {
                detail: "invalid metadata".to_owned(),
            };
            let failure =
                ObservedFailure::new(request.clone(), completed.clone(), underlying.clone());

            assert_eq!(failure.request(), &request);
            assert_eq!(failure.child(), &completed);
            assert_eq!(failure.underlying(), &underlying);
            assert_eq!(
                failure.to_string(),
                "cargo metadata returned an unusable document: invalid metadata"
            );
            assert_eq!(
                failure.source().map(ToString::to_string),
                Some("cargo metadata returned an unusable document: invalid metadata".to_owned())
            );
        }

        #[test]
        fn delegates_an_observed_error_boundary_to_its_underlying_refusal() {
            let error = MetadataError::observed(
                metadata_request(Vec::new()),
                child("{}", "", Completion::Succeeded),
                MetadataError::Schema {
                    detail: "invalid metadata".to_owned(),
                },
            );

            assert_eq!(error.class(), FailureClass::Tooling);
            assert_eq!(
                error.to_string(),
                "cargo metadata returned an unusable document: invalid metadata"
            );
            assert_eq!(
                error.source().map(ToString::to_string),
                Some("cargo metadata returned an unusable document: invalid metadata".to_owned())
            );
        }

        #[test]
        fn keeps_an_ordinary_error_outside_the_observed_carrier() {
            let error = MetadataError::Schema {
                detail: "invalid metadata".to_owned(),
            };

            let result = error.clone().into_observed();

            assert_eq!(result, Err(error));
        }

        #[test]
        fn retains_truncation_with_its_exact_completed_child() {
            let total = u64::try_from(StdoutCapture::Diagnostic.limit())
                .expect("the diagnostic limit must fit")
                .checked_add(1)
                .expect("the truncated total must fit");
            let completed = child_with_total("{}", total, "", Completion::Succeeded);
            let environment = vec![("CARGO_HOME".to_owned(), "/cargo".to_owned())];
            let executor = Fixed::returning(Ok(completed.clone()));

            let result = acquire_cancellable(
                &executor,
                Path::new("/repo"),
                Path::new("/repo"),
                environment.clone(),
                &Cancellation::new(),
            );
            let expected = Some(MetadataError::observed(
                metadata_request(environment),
                completed,
                MetadataError::Truncated {
                    limit: StdoutCapture::Diagnostic.limit(),
                    total,
                },
            ));

            assert_eq!(result.err(), expected);
        }

        #[test]
        fn retains_malformed_json_with_its_exact_completed_child() {
            let completed = child("{}", "", Completion::Succeeded);
            let executor = Fixed::returning(Ok(completed.clone()));

            let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
            let expected = Some(MetadataError::observed(
                metadata_request(Vec::new()),
                completed,
                MetadataError::Schema {
                    detail: "missing field `packages` at line 1 column 2".to_owned(),
                },
            ));

            assert_eq!(result.err(), expected);
        }

        #[test]
        fn retains_identity_projection_with_its_exact_completed_child() {
            let document = r#"{"packages":[{"name":"alpha","targets":[
                {"name":"9alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}]}]}"#;
            let completed = child(document, "", Completion::Succeeded);
            let executor = Fixed::returning(Ok(completed.clone()));

            let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
            let expected = Some(MetadataError::observed(
                metadata_request(Vec::new()),
                completed,
                MetadataError::Identity {
                    component: "target name 9alpha".to_owned(),
                    source: function::Error::Malformed {
                        domain: "target name",
                        detail: "a name starts with an ASCII letter".to_owned(),
                    },
                },
            ));

            assert_eq!(result.err(), expected);
        }

        #[test]
        fn retains_foreign_root_projection_with_its_exact_completed_child() {
            let document = r#"{"packages":[{"name":"alpha","targets":[
                {"name":"alpha","kind":["lib"],"src_path":"/elsewhere/src/lib.rs"}]}]}"#;
            let completed = child(document, "", Completion::Succeeded);
            let executor = Fixed::returning(Ok(completed.clone()));

            let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
            let expected = Some(MetadataError::observed(
                metadata_request(Vec::new()),
                completed,
                MetadataError::ForeignRoot {
                    root: "/elsewhere/src/lib.rs".to_owned(),
                },
            ));

            assert_eq!(result.err(), expected);
        }

        #[test]
        fn retains_feature_projection_with_its_exact_completed_child() {
            let document = r#"{"packages":[{"name":"alpha","targets":[],
                "features":{"default":["absent"]}}]}"#;
            let completed = child(document, "", Completion::Succeeded);
            let executor = Fixed::returning(Ok(completed.clone()));

            let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
            let expected = Some(MetadataError::observed(
                metadata_request(Vec::new()),
                completed,
                MetadataError::UnresolvableFeature {
                    package: "alpha".to_owned(),
                    feature: "default".to_owned(),
                    entry: "absent".to_owned(),
                },
            ));

            assert_eq!(result.err(), expected);
        }

        #[test]
        fn retains_index_projection_with_its_exact_completed_child() {
            let document = r#"{"packages":[{"name":"alpha","targets":[
                {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"},
                {"name":"alpha","kind":["lib"],"src_path":"/repo/src/other.rs"}]}]}"#;
            let completed = child(document, "", Completion::Succeeded);
            let executor = Fixed::returning(Ok(completed.clone()));

            let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
            let expected = Some(MetadataError::observed(
                metadata_request(Vec::new()),
                completed,
                MetadataError::Index {
                    source: cargo::Error::DuplicateTarget {
                        target: "alpha:lib:alpha".to_owned(),
                    },
                },
            ));

            assert_eq!(result.err(), expected);
        }

        #[test]
        fn interruption_starts_no_metadata_child_or_parse() {
            let executor = Fixed::successful("not metadata");
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let execution = acquire_cancellable(
                &executor,
                Path::new("/repo"),
                Path::new("/repo"),
                Vec::new(),
                &cancellation,
            )
            .expect("interruption is exact execution evidence, not a metadata refusal");

            assert!(matches!(&execution, ChildExecution::Cancelled(_)));
            let ChildExecution::Cancelled(cancelled) = execution else {
                return;
            };
            assert_eq!(
                cancelled.request().rendered(),
                "cargo metadata --format-version 1 --no-deps"
            );
            assert!(cancelled.child().is_none());
            assert_eq!(executor.requests.into_inner(), Vec::new());
        }
    }
}

#[cfg(test)]
/// Property tests for completed-child evidence preservation.
#[expect(
    clippy::expect_used,
    reason = "generated fixtures are materialized during arrangement"
)]
mod proptests {
    mod acquire {
        use crate::cargo::metadata::{
            Error as MetadataError, ObservedFailure, RawMetadata, acquire,
        };
        use crate::model::task::{Capture, FailedExit, Observation};
        use crate::process::{
            CancellableChildExecution, Cancellation, ChildRequest, ChildResult, Completion,
            Error as ProcessError, Executor, StdoutCapture, default_execute_cancellable,
        };
        use core::num::NonZeroU8;
        use proptest::prelude::*;
        use std::path::Path;

        /// An executor replaying one naturally completed child.
        #[derive(Debug)]
        struct Fixed(ChildResult);

        impl Executor for Fixed {
            fn execute(&self, _request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                Ok(self.0.clone())
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// One exact metadata request.
        fn metadata_request() -> ChildRequest {
            ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec![
                    "metadata".to_owned(),
                    "--format-version".to_owned(),
                    "1".to_owned(),
                    "--no-deps".to_owned(),
                ],
                directory: Path::new("/repo").to_path_buf(),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            }
        }

        /// One exact completed child with explicit stdout accounting.
        fn child(
            stdout: &str,
            stdout_total: u64,
            stderr: &str,
            completion: Completion,
        ) -> ChildResult {
            let stderr_total = u64::try_from(stderr.len()).expect("stderr length must fit");
            ChildResult {
                completion,
                observation: Observation::captured(
                    Capture::new(stdout, stdout_total).expect("stdout must be representable"),
                    Capture::new(stderr, stderr_total).expect("stderr must be representable"),
                ),
            }
        }

        proptest! {
            #[test]
            fn retains_every_generated_failed_exit(
                code in 1..=u8::MAX,
                detail in "[a-z]{0,32}",
            ) {
                let exit = FailedExit::Code {
                    code: NonZeroU8::new(code).expect("generated code is non-zero"),
                };
                let completed = child("", 0, &detail, Completion::Failed { exit });
                let executor = Fixed(completed.clone());
                let expected = Some(Ok(ObservedFailure::new(
                    metadata_request(),
                    completed,
                    MetadataError::Failed { detail },
                )));

                let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
                let observed = result.err().map(MetadataError::into_observed);

                prop_assert_eq!(observed, expected);
            }

            #[test]
            fn retains_every_generated_truncation(
                excess in 1..=u16::MAX,
                retained in "[a-z]{0,32}",
            ) {
                let limit = StdoutCapture::Diagnostic.limit();
                let total = u64::try_from(limit)
                    .expect("the diagnostic limit must fit")
                    .checked_add(u64::from(excess))
                    .expect("the generated total must fit");
                let completed = child(&retained, total, "", Completion::Succeeded);
                let executor = Fixed(completed.clone());
                let expected = Some(Ok(ObservedFailure::new(
                    metadata_request(),
                    completed,
                    MetadataError::Truncated { limit, total },
                )));

                let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
                let observed = result.err().map(MetadataError::into_observed);

                prop_assert_eq!(observed, expected);
            }

            #[test]
            fn retains_every_generated_scalar_schema_refusal(token in "[a-z]{1,32}") {
                let document = format!("\"{token}\"");
                let total = u64::try_from(document.len()).expect("document length must fit");
                let completed = child(&document, total, "", Completion::Succeeded);
                let executor = Fixed(completed.clone());
                let detail = serde_json::from_str::<RawMetadata>(&document)
                    .expect_err("a JSON scalar is not metadata")
                    .to_string();
                let expected = Some(Ok(ObservedFailure::new(
                    metadata_request(),
                    completed,
                    MetadataError::Schema { detail },
                )));

                let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
                let observed = result.err().map(MetadataError::into_observed);

                prop_assert_eq!(observed, expected);
            }

            #[test]
            fn retains_every_generated_foreign_root_projection(segment in "[a-z]{1,16}") {
                let root = format!("/outside/{segment}/lib.rs");
                let document = format!(
                    "{{\"packages\":[{{\"name\":\"alpha\",\"targets\":[{{\"name\":\"alpha\",\"kind\":[\"lib\"],\"src_path\":\"{root}\"}}]}}]}}"
                );
                let total = u64::try_from(document.len()).expect("document length must fit");
                let completed = child(&document, total, "", Completion::Succeeded);
                let executor = Fixed(completed.clone());
                let expected = Some(Ok(ObservedFailure::new(
                    metadata_request(),
                    completed,
                    MetadataError::ForeignRoot { root },
                )));

                let result = acquire(&executor, Path::new("/repo"), Path::new("/repo"));
                let observed = result.err().map(MetadataError::into_observed);

                prop_assert_eq!(observed, expected);
            }
        }
    }
}
