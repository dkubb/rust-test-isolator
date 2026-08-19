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
//! The same document also supplies each package's feature table, from
//! which the effective feature set of IDEA Section 3 is computed: the
//! `default` feature and its transitive closure over the package's own
//! features, which is exactly what Cargo enables when no feature flag
//! is passed. A package that declares no `default` feature enables
//! nothing. Entries that name another package's surface (`dep:...`
//! and `crate/feature`) do not set a `cfg` on this package and are
//! skipped, while an entry naming a feature the package does not
//! declare is unresolvable and refuses — an unresolved feature set
//! would make every `cfg(feature = "...")` evaluate inactive and turn
//! a compiled function into a false discovery refusal.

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
#![expect(
    clippy::single_call_fn,
    reason = "each acquisition step is one named single-call helper so the rules stay reviewable"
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

/// The target kind of a package's library.
pub const LIBRARY_KINDS: [&str; 3] = ["lib", "rlib", "proc-macro"];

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
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Child { source } => source.class(),
            Self::Index { source } => source.class(),
            Self::Failed { .. } | Self::Schema { .. } => FailureClass::Tooling,
            Self::Identity { .. } | Self::ForeignRoot { .. } | Self::UnresolvableFeature { .. } => {
                FailureClass::Discovery
            }
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Child { source } => write!(f, "{source}"),
            Self::Failed { detail } => write!(f, "cargo metadata failed: {detail}"),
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
            Self::Failed { .. }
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
}

/// One raw package.
#[derive(Debug, Deserialize)]
struct RawPackage {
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
    reason = "the context is exactly the module index and the effective feature sets: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceContext {
    /// The relation from source paths to targets and modules.
    pub index: ModuleIndex,
    /// Each package's effective feature set, in canonical order.
    pub features: BTreeMap<PackageName, Vec<String>>,
}

/// Acquires the workspace's module index and effective feature sets.
///
/// `workspace` is the directory the query runs in and `root` is the
/// canonical repository root every reported path is made relative to.
///
/// # Errors
///
/// Returns a refusal when the child cannot run, the query fails, the
/// document is unusable, a name lies outside the validated grammar, a
/// target is rooted outside the repository, a feature set cannot be
/// resolved, or the acquired targets do not form a usable index.
#[inline]
pub fn acquire(
    executor: &dyn Executor,
    workspace: &Path,
    root: &Path,
) -> Result<WorkspaceContext, Error> {
    let request = request(workspace, Vec::new());
    let result = executor.execute(&request)?;
    project(&result, root)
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
        ChildExecution::Completed(result) => project(&result, root).map(ChildExecution::Completed),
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
    let document = result.observation.stdout().retained();
    Ok(WorkspaceContext {
        index: ModuleIndex::new(parse(document, root)?)?,
        features: features(document)?,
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
        for target in &package.targets {
            let Some(kind) = supported_kind(&target.kind) else {
                continue;
            };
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
                FailureClass::Discovery,
                FailureClass::Discovery,
                FailureClass::Discovery,
                FailureClass::Discovery,
            ];
            for (position, (error, class)) in errors.into_iter().zip(classes).enumerate() {
                assert_eq!(error.class(), class);
                assert_eq!(error.source().is_some(), matches!(position, 0 | 3 | 6));
                assert!(!error.to_string().is_empty());
            }
        }
    }

    mod parse {
        use crate::cargo::metadata::{Error, parse};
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
        use crate::cargo::metadata::{Error as MetadataError, acquire, acquire_cancellable};
        use crate::model::repository::RepositoryPath;
        use crate::model::task::{Capture, FailedExit, Observation};
        use crate::process::{
            CancellableChildExecution, Cancellation, ChildExecution, ChildRequest, ChildResult,
            Completion, Error as ProcessError, Executor, default_execute_cancellable,
        };
        use core::cell::RefCell;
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
            let stdout_total = u64::try_from(stdout.len()).unwrap_or(u64::MAX);
            let stderr_total = u64::try_from(stderr.len()).unwrap_or(u64::MAX);
            ChildResult {
                completion,
                observation: Observation::captured(
                    Capture::new(stdout, stdout_total).expect("the fixture output must record"),
                    Capture::new(stderr, stderr_total)
                        .expect("the fixture diagnostics must record"),
                ),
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
        fn retains_a_child_execution_failure() {
            let executor = Fixed::returning(Err(ProcessError::Spawn {
                command: "cargo metadata".to_owned(),
                detail: "injected".to_owned(),
            }));

            let error = acquire(&executor, Path::new("/repo"), Path::new("/repo"))
                .expect_err("a child failure must propagate");
            let cancellable = acquire_cancellable(
                &executor,
                Path::new("/repo"),
                Path::new("/repo"),
                Vec::new(),
                &Cancellation::new(),
            )
            .expect_err("the cancellable child failure must propagate");

            assert!(matches!(error, MetadataError::Child { .. }));
            assert!(matches!(cancellable, MetadataError::Child { .. }));
        }

        #[test]
        fn refuses_an_unsuccessful_metadata_query() {
            let code = NonZeroU8::new(1).expect("one is non-zero");
            let executor = Fixed::returning(Ok(child(
                "",
                "metadata failed",
                Completion::Failed {
                    exit: FailedExit::Code { code },
                },
            )));

            let error = acquire(&executor, Path::new("/repo"), Path::new("/repo"))
                .expect_err("a failed query must refuse");

            assert!(matches!(error, MetadataError::Failed { .. }));
            assert!(error.to_string().contains("metadata failed"));
        }

        #[test]
        fn retains_each_context_composition_failure() {
            let invalid_schema = Fixed::successful("{}");
            let schema = acquire(&invalid_schema, Path::new("/repo"), Path::new("/repo"))
                .expect_err("an invalid document must refuse");
            assert!(matches!(schema, MetadataError::Schema { .. }));

            let duplicates = r#"{"packages":[{"name":"alpha","targets":[
                {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"},
                {"name":"alpha","kind":["lib"],"src_path":"/repo/src/other.rs"}]}]}"#;
            let index = acquire(
                &Fixed::successful(duplicates),
                Path::new("/repo"),
                Path::new("/repo"),
            )
            .expect_err("duplicate targets must refuse");
            assert!(matches!(index, MetadataError::Index { .. }));

            let unresolved = r#"{"packages":[{"name":"alpha","targets":[
                {"name":"alpha","kind":["lib"],"src_path":"/repo/src/lib.rs"}],
                "features":{"default":["absent"]}}]}"#;
            let feature = acquire(
                &Fixed::successful(unresolved),
                Path::new("/repo"),
                Path::new("/repo"),
            )
            .expect_err("an unresolved feature must refuse");
            assert!(matches!(feature, MetadataError::UnresolvableFeature { .. }));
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
