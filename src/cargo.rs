//! Workspace and module context (ARCHITECTURE Section 7.1).
//!
//! Discovery needs one question answered about every changed path: is
//! it Rust source, and if so which Cargo target compiles it and at
//! which logical module path. This module answers exactly that from
//! validated Cargo targets plus the explicit module declarations in
//! the captured before and after source trees.
//!
//! A target owns its exact root plus the source files reached by its
//! active `mod` declarations. Module-file paths follow rustc's
//! conventional `name.rs` and `name/mod.rs` rules; declarations that
//! resolve to neither or both refuse. This graph evidence matters for
//! ordinary packages with both `src/lib.rs` and `src/main.rs`: sharing
//! a directory does not mean both targets compile every Rust file in
//! it.
//!
//! ARCHITECTURE Section 7.1 permits a path claimed by several enabled
//! targets to be represented with distinct target identities or
//! refused, but never silently assigned to the first match. This
//! implementation refuses, with every candidate as evidence: the
//! multi-identity representation needs a task-planning decision that
//! Stage 3 does not own.
//!
//! Acquiring the target list from `cargo metadata` is a separate
//! adapter that a later stage adds; nothing here reads the filesystem
//! or spawns a process.

#![expect(
    clippy::implicit_return,
    reason = "the index uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible location is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from target source to located module"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each location step is one named single-call helper so the rules stay reviewable"
)]

/// Cargo metadata acquisition (ARCHITECTURE Section 7.1).
#[path = "cargo/metadata.rs"]
pub mod metadata;

use crate::failure::FailureClass;
use crate::model::function::{CargoTarget, Identifier, ModulePath, PackageName};
use crate::model::repository::{PathSegment, RepositoryPath};
use crate::source::config::{self, Activity, Configuration, attributes_activity};
use core::error;
use core::fmt;
use std::collections::BTreeMap;
use syn::punctuated::Punctuated;
use syn::{Item, ItemMod, Meta, Token};

/// The file extension every Rust source file carries.
pub const RUST_EXTENSION: &str = ".rs";

/// The root file names that own the directory they sit in rather than
/// a directory named after themselves.
pub const DIRECTORY_OWNING_STEMS: [&str; 3] = ["lib", "main", "mod"];

/// One failure while relating source paths to targets and modules.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the workspace-context refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Two recorded targets share one identity.
    DuplicateTarget {
        /// The repeated target's rendering.
        target: String,
    },
    /// One path is claimed by several equally specific targets.
    AmbiguousPath {
        /// The claimed path.
        path: RepositoryPath,
        /// Every claiming target's rendering, in canonical order.
        candidates: Vec<String>,
    },
    /// A target's explicit Rust module graph could not be resolved.
    ModuleGraph {
        /// The target whose graph is unusable.
        target: String,
        /// The exact graph refusal.
        detail: String,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    ///
    /// Every refusal here is a discovery refusal: the tool cannot say
    /// which function a changed path would name.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        FailureClass::Discovery
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateTarget { target } => {
                write!(f, "target {target} is recorded more than once")
            }
            Self::AmbiguousPath { path, candidates } => write!(
                f,
                "path {path} is claimed by several targets: {}",
                candidates.join(", ")
            ),
            Self::ModuleGraph { target, detail } => {
                write!(f, "target {target} has an unusable module graph: {detail}")
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// One Cargo target and the root source file it compiles.
#[expect(
    clippy::exhaustive_structs,
    reason = "a source target is exactly its identity and root file: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceTarget {
    /// The target's identity.
    pub target: CargoTarget,
    /// The target's root source file, relative to the repository root.
    pub root: RepositoryPath,
}

impl SourceTarget {
    /// The directory whose Rust files are this target's modules.
    ///
    /// `None` names the repository root, which no target can own
    /// because a root file always sits inside at least one directory.
    #[inline]
    #[must_use]
    pub fn module_directory(&self) -> Option<RepositoryPath> {
        let parent_count = self.root.segments().skip(1).count();
        let stem = stem(self.root.last_segment().text())?;
        let mut components: Vec<&str> = self
            .root
            .segments()
            .take(parent_count)
            .map(PathSegment::text)
            .collect();
        if !DIRECTORY_OWNING_STEMS.contains(&stem) {
            components.push(stem);
        }
        RepositoryPath::parse(&components.join("/")).ok()
    }
}

/// One located source path: the target that compiles it and the
/// logical module path it carries.
#[expect(
    clippy::exhaustive_structs,
    reason = "a location is exactly its target and module path: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Location {
    /// The Cargo target that compiles the path.
    pub target: CargoTarget,
    /// The logical module path from the target's root.
    pub module: ModulePath,
}

/// The relation from repository paths to targets and module paths
/// (ARCHITECTURE Section 7.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleIndex {
    /// Every recorded target, keyed by identity so a duplicate is
    /// unrepresentable.
    targets: BTreeMap<CargoTarget, SourceTarget>,
    /// Exact source-file claims. Metadata contributes only target
    /// roots; explicit module-graph resolution contributes descendants.
    claims: BTreeMap<RepositoryPath, Vec<Location>>,
}

impl ModuleIndex {
    /// Records the enabled targets of one workspace.
    ///
    /// # Errors
    ///
    /// Returns an error when two records share one target identity.
    #[inline]
    pub fn new(targets: Vec<SourceTarget>) -> Result<Self, Error> {
        let mut keyed: BTreeMap<CargoTarget, SourceTarget> = BTreeMap::new();
        for source in targets {
            let key = source.target.clone();
            if keyed.insert(key.clone(), source).is_some() {
                return Err(Error::DuplicateTarget {
                    target: key.to_string(),
                });
            }
        }
        let mut claims = BTreeMap::new();
        for source in keyed.values() {
            claim(
                &mut claims,
                source.root.clone(),
                Location {
                    target: source.target.clone(),
                    module: ModulePath::default(),
                },
            );
        }
        Ok(Self {
            targets: keyed,
            claims,
        })
    }

    /// Resolves exact source ownership from each target's Rust module
    /// graph on both captured source sides.
    ///
    /// The current root is mandatory because Cargo reported it for the
    /// current workspace. A missing historical root means the target
    /// did not exist on that side. Every active out-of-file `mod`
    /// declaration must resolve to exactly one conventional module
    /// file; unsupported path overrides and undecidable gates refuse.
    ///
    /// # Errors
    ///
    /// Returns an error for duplicate targets or any unusable module
    /// graph.
    #[inline]
    pub fn from_sources<'configuration, Before, After, Config>(
        targets: Vec<SourceTarget>,
        before: Before,
        after: After,
        configuration: Config,
    ) -> Result<Self, Error>
    where
        Before: Fn(&RepositoryPath) -> Option<String>,
        After: Fn(&RepositoryPath) -> Option<String>,
        Config: Fn(&PackageName) -> Option<&'configuration Configuration>,
    {
        let mut index = Self::new(targets)?;
        let mut claims = index.claims.clone();
        for source in index.targets.values() {
            let target = source.target.to_string();
            let configured =
                configuration(&source.target.package).ok_or_else(|| Error::ModuleGraph {
                    target: target.clone(),
                    detail: format!(
                        "package {} has no effective configuration",
                        source.target.package
                    ),
                })?;
            if let Some(text) = before(&source.root) {
                resolve_graph(source, &text, &before, configured, &mut claims)?;
            }
            let text = after(&source.root).ok_or_else(|| Error::ModuleGraph {
                target: target.clone(),
                detail: format!("current root {} has no UTF-8 source", source.root),
            })?;
            resolve_graph(source, &text, &after, configured, &mut claims)?;
        }
        index.claims = claims;
        Ok(index)
    }

    /// Every recorded target in canonical identity order.
    #[inline]
    pub fn targets(&self) -> impl Iterator<Item = &SourceTarget> {
        self.targets.values()
    }

    /// Locates one repository path.
    ///
    /// Returns `None` for a path no enabled target compiles, which
    /// includes every non-Rust path.
    ///
    /// # Errors
    ///
    /// Returns an error when several equally specific targets claim
    /// the path, or the path names a module component that is not a
    /// Rust identifier.
    #[inline]
    pub fn locate(&self, path: &RepositoryPath) -> Result<Option<Location>, Error> {
        let Some(found) = self.claims.get(path) else {
            return Ok(None);
        };
        let [location] = found.as_slice() else {
            return Err(Error::AmbiguousPath {
                path: path.clone(),
                candidates: found
                    .iter()
                    .map(|location| location.target.to_string())
                    .collect(),
            });
        };
        Ok(Some(location.clone()))
    }
}

/// Resolves one target root and every active module it declares.
fn resolve_graph<Read>(
    source: &SourceTarget,
    text: &str,
    read: &Read,
    configuration: &Configuration,
    claims: &mut BTreeMap<RepositoryPath, Vec<Location>>,
) -> Result<(), Error>
where
    Read: Fn(&RepositoryPath) -> Option<String>,
{
    let target = source.target.to_string();
    let parsed = syn::parse_file(text).map_err(|failure| Error::ModuleGraph {
        target: target.clone(),
        detail: format!("root {} did not parse: {failure}", source.root),
    })?;
    claim(
        claims,
        source.root.clone(),
        Location {
            target: source.target.clone(),
            module: ModulePath::default(),
        },
    );
    let directory = source
        .module_directory()
        .ok_or_else(|| Error::ModuleGraph {
            target,
            detail: format!("root {} has no module directory", source.root),
        })?;
    walk_modules(
        source,
        &parsed.items,
        &directory,
        &[],
        read,
        configuration,
        claims,
    )
}

/// Walks explicit module declarations below one declaring module.
fn walk_modules<Read>(
    source: &SourceTarget,
    items: &[Item],
    directory: &RepositoryPath,
    module: &[Identifier],
    read: &Read,
    configuration: &Configuration,
    claims: &mut BTreeMap<RepositoryPath, Vec<Location>>,
) -> Result<(), Error>
where
    Read: Fn(&RepositoryPath) -> Option<String>,
{
    for item in items {
        let Item::Mod(declaration) = item else {
            continue;
        };
        let activity =
            attributes_activity(&declaration.attrs, configuration).map_err(|failure| {
                graph_error(
                    source,
                    format!(
                        "module {} has an unusable gate: {failure}",
                        declaration.ident
                    ),
                )
            })?;
        match activity {
            Activity::Inactive => continue,
            Activity::Unknown => {
                return Err(graph_error(
                    source,
                    format!("module {} has an undecidable gate", declaration.ident),
                ));
            }
            Activity::Active => {}
        }
        if has_path_override(source, declaration, configuration)? {
            return Err(graph_error(
                source,
                format!(
                    "module {} uses an unsupported path override",
                    declaration.ident
                ),
            ));
        }
        let identifier = Identifier::parse(&declaration.ident.to_string()).map_err(|failure| {
            graph_error(
                source,
                format!(
                    "module {} has an unusable identity: {failure}",
                    declaration.ident
                ),
            )
        })?;
        let mut nested = module.to_vec();
        nested.push(identifier);
        let nested_directory = joined(directory, &declaration.ident.to_string())?;
        match &declaration.content {
            Some((_brace, nested_items)) => walk_modules(
                source,
                nested_items,
                &nested_directory,
                &nested,
                read,
                configuration,
                claims,
            )?,
            None => resolve_external(
                source,
                declaration,
                directory,
                &nested,
                read,
                configuration,
                claims,
            )?,
        }
    }
    Ok(())
}

/// Whether one active module declaration applies a source-path
/// override outside the supported conventional resolver.
fn has_path_override(
    source: &SourceTarget,
    declaration: &ItemMod,
    configuration: &Configuration,
) -> Result<bool, Error> {
    for attribute in &declaration.attrs {
        if attribute.path().is_ident("path") {
            return Ok(true);
        }
        if !attribute.path().is_ident("cfg_attr") {
            continue;
        }
        let arguments = attribute
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .map_err(|failure| {
                graph_error(
                    source,
                    format!(
                        "module {} has an unusable cfg_attr: {failure}",
                        declaration.ident
                    ),
                )
            })?;
        let Some(predicate) = arguments.first() else {
            continue;
        };
        if config::evaluate(predicate, configuration).map_err(|failure| {
            graph_error(
                source,
                format!(
                    "module {} has an unusable cfg_attr: {failure}",
                    declaration.ident
                ),
            )
        })? == Activity::Active
            && arguments
                .iter()
                .skip(1)
                .any(|applied| applied.path().is_ident("path"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Resolves one out-of-file module declaration to exactly one source.
fn resolve_external<Read>(
    source: &SourceTarget,
    declaration: &ItemMod,
    directory: &RepositoryPath,
    module: &[Identifier],
    read: &Read,
    configuration: &Configuration,
    claims: &mut BTreeMap<RepositoryPath, Vec<Location>>,
) -> Result<(), Error>
where
    Read: Fn(&RepositoryPath) -> Option<String>,
{
    let nested_directory = joined(directory, &declaration.ident.to_string())?;
    let flat = joined(directory, &format!("{}.rs", declaration.ident))?;
    let rooted = joined(&nested_directory, "mod.rs")?;
    let candidates = [flat.clone(), rooted.clone()];
    let found: Vec<(RepositoryPath, String)> = candidates
        .into_iter()
        .filter_map(|path| read(&path).map(|text| (path, text)))
        .collect();
    let (path, text) = match found.as_slice() {
        [] => {
            return Err(graph_error(
                source,
                format!(
                    "module {} resolves to neither {flat} nor {rooted}",
                    declaration.ident
                ),
            ));
        }
        [(path, text)] => (path, text),
        [(first, _), (second, _)] => {
            return Err(graph_error(
                source,
                format!(
                    "module {} resolves to both {first} and {second}",
                    declaration.ident
                ),
            ));
        }
        _ => {
            return Err(graph_error(
                source,
                format!(
                    "module {} has too many source candidates",
                    declaration.ident
                ),
            ));
        }
    };
    let parsed = syn::parse_file(text).map_err(|failure| {
        graph_error(
            source,
            format!("module source {path} did not parse: {failure}"),
        )
    })?;
    let logical = ModulePath::new(module.to_vec()).map_err(|failure| {
        graph_error(
            source,
            format!("module {} is unusable: {failure}", declaration.ident),
        )
    })?;
    claim(
        claims,
        path.clone(),
        Location {
            target: source.target.clone(),
            module: logical,
        },
    );
    walk_modules(
        source,
        &parsed.items,
        &nested_directory,
        module,
        read,
        configuration,
        claims,
    )
}

/// Appends one safe repository path component.
fn joined(directory: &RepositoryPath, component: &str) -> Result<RepositoryPath, Error> {
    RepositoryPath::parse(&format!("{directory}/{component}")).map_err(|failure| {
        Error::ModuleGraph {
            target: "module resolver".to_owned(),
            detail: format!("module path {directory}/{component} is unusable: {failure}"),
        }
    })
}

/// Records one target claim exactly once across both source sides.
fn claim(
    claims: &mut BTreeMap<RepositoryPath, Vec<Location>>,
    path: RepositoryPath,
    location: Location,
) {
    let owners = claims.entry(path).or_default();
    if !owners.contains(&location) {
        owners.push(location);
        owners.sort();
    }
}

/// One target-scoped module-graph refusal.
fn graph_error(source: &SourceTarget, detail: String) -> Error {
    Error::ModuleGraph {
        target: source.target.to_string(),
        detail,
    }
}

/// The stem of one Rust source file name, or `None` for any other
/// file.
fn stem(name: &str) -> Option<&str> {
    name.strip_suffix(RUST_EXTENSION)
}

#[cfg(test)]
/// Workspace-context tests: the module directory each root file owns,
/// the module path each source file carries, and the refusals of
/// ARCHITECTURE Section 7.1, grouped by contract function.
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
    use super::{ModuleIndex, SourceTarget};
    use crate::model::function::{CargoTarget, PackageName, TargetKind, TargetName};
    use crate::model::repository::RepositoryPath;
    use crate::source::config::Configuration;
    use std::collections::BTreeMap;

    /// One recorded target of the given kind and root file.
    fn source(name: &str, kind: TargetKind, root: &str) -> SourceTarget {
        SourceTarget {
            target: CargoTarget {
                package: PackageName::parse("alpha").expect("the package must parse"),
                name: TargetName::parse(name).expect("the target must parse"),
                kind,
            },
            root: path(root),
        }
    }

    /// One canonical repository path.
    fn path(text: &str) -> RepositoryPath {
        RepositoryPath::parse(text).expect("the path must parse")
    }

    /// Resolves fixed source graphs with identical historical and
    /// current sides.
    fn resolved(
        targets: Vec<SourceTarget>,
        files: &[(&str, &str)],
    ) -> Result<ModuleIndex, super::Error> {
        let sources: BTreeMap<String, String> = files
            .iter()
            .map(|(file, text)| ((*file).to_owned(), (*text).to_owned()))
            .collect();
        let configuration = Configuration::new(&["unix"], &[], &[]).map_err(|failure| {
            super::Error::ModuleGraph {
                target: "fixture".to_owned(),
                detail: failure.to_string(),
            }
        })?;
        ModuleIndex::from_sources(
            targets,
            |file| sources.get(&file.to_string()).cloned(),
            |file| sources.get(&file.to_string()).cloned(),
            |_package| Some(&configuration),
        )
    }

    /// Resolves one conventional library plus binary package.
    fn graph(files: &[(&str, &str)]) -> Result<ModuleIndex, super::Error> {
        resolved(
            vec![
                source("alpha", TargetKind::Library, "src/lib.rs"),
                source("alpha", TargetKind::Binary, "src/main.rs"),
            ],
            files,
        )
    }

    /// An index holding one library target rooted at `src/lib.rs`.
    fn library() -> ModuleIndex {
        resolved(
            vec![source("alpha", TargetKind::Library, "src/lib.rs")],
            &[
                ("src/lib.rs", "mod model;"),
                ("src/model.rs", "mod function;"),
                ("src/model/function.rs", "pub fn value() {}"),
            ],
        )
        .expect("the graph must resolve")
    }

    mod module_directory {
        use super::{TargetKind, source};

        #[test]
        fn gives_a_library_root_its_own_directory() {
            let directory = source("alpha", TargetKind::Library, "src/lib.rs")
                .module_directory()
                .expect("the directory must exist");
            assert_eq!(directory.to_string(), "src");
        }

        #[test]
        fn gives_a_nested_module_root_its_own_directory() {
            let directory = source("alpha", TargetKind::Library, "src/deep/mod.rs")
                .module_directory()
                .expect("the directory must exist");
            assert_eq!(directory.to_string(), "src/deep");
        }

        #[test]
        fn gives_any_other_root_a_directory_named_after_its_stem() {
            let directory = source("tool", TargetKind::Binary, "src/bin/tool.rs")
                .module_directory()
                .expect("the directory must exist");
            assert_eq!(directory.to_string(), "src/bin/tool");
        }

        #[test]
        fn has_no_directory_for_a_repository_root_library() {
            let directory = source("alpha", TargetKind::Library, "lib.rs").module_directory();
            assert_eq!(directory, None);
        }

        #[test]
        fn refuses_a_root_without_a_rust_extension() {
            let directory = source("alpha", TargetKind::Library, "src/lib.txt").module_directory();
            assert_eq!(directory, None);
        }
    }

    mod locate {
        use super::{TargetKind, graph, library, path, resolved, source};

        #[test]
        fn places_the_root_file_at_the_root_module() {
            let location = library()
                .locate(&path("src/lib.rs"))
                .expect("the path must locate")
                .expect("the library must claim its root");
            assert!(location.module.is_root());
            assert_eq!(location.target.name.text(), "alpha");
        }

        #[test]
        fn names_a_direct_module_file() {
            let location = library()
                .locate(&path("src/model.rs"))
                .expect("the path must locate")
                .expect("the library must claim the module");
            assert_eq!(location.module.to_string(), "model");
        }

        #[test]
        fn names_a_nested_module_file() {
            let location = library()
                .locate(&path("src/model/function.rs"))
                .expect("the path must locate")
                .expect("the library must claim the module");
            assert_eq!(location.module.to_string(), "model::function");
        }

        #[test]
        fn folds_a_module_root_into_its_directory() {
            let index = graph(&[
                ("src/lib.rs", "mod model;"),
                ("src/main.rs", "fn main() {}"),
                ("src/model/mod.rs", "pub fn value() {}"),
            ])
            .expect("the graph must resolve");
            let location = index
                .locate(&path("src/model/mod.rs"))
                .expect("the path must locate")
                .expect("the library must claim the module");
            assert_eq!(location.module.to_string(), "model");
        }

        #[test]
        fn ignores_a_path_no_target_compiles() {
            let location = library()
                .locate(&path("docs/PLAN.md"))
                .expect("the path must locate");
            assert_eq!(location, None);
        }

        #[test]
        fn ignores_a_non_rust_file_inside_a_module_directory() {
            let location = library()
                .locate(&path("src/fixtures/data.json"))
                .expect("the path must locate");
            assert_eq!(location, None);
        }

        #[test]
        fn gives_a_binary_root_to_its_own_target() {
            let index = resolved(
                vec![
                    source("alpha", TargetKind::Library, "src/lib.rs"),
                    source("tool", TargetKind::Binary, "src/bin/tool.rs"),
                ],
                &[
                    ("src/lib.rs", "pub fn value() {}"),
                    ("src/bin/tool.rs", "fn main() {}"),
                ],
            )
            .expect("the graphs must resolve");
            let location = index
                .locate(&path("src/bin/tool.rs"))
                .expect("the path must locate")
                .expect("the binary must claim its root");
            assert_eq!(location.target.name.text(), "tool");
            assert!(location.module.is_root());
        }

        #[test]
        fn gives_a_binary_submodule_to_the_most_specific_target() {
            let index = resolved(
                vec![
                    source("alpha", TargetKind::Library, "src/lib.rs"),
                    source("tool", TargetKind::Binary, "src/bin/tool.rs"),
                ],
                &[
                    ("src/lib.rs", "pub fn value() {}"),
                    ("src/bin/tool.rs", "mod helper; fn main() {}"),
                    ("src/bin/tool/helper.rs", "pub fn run() {}"),
                ],
            )
            .expect("the graphs must resolve");
            let location = index
                .locate(&path("src/bin/tool/helper.rs"))
                .expect("the path must locate")
                .expect("the binary must claim the module");
            assert_eq!(location.target.name.text(), "tool");
            assert_eq!(location.module.to_string(), "helper");
        }
    }

    mod from_sources {
        use super::{TargetKind, graph, path};
        use crate::failure::FailureClass;

        #[test]
        fn gives_a_library_only_module_to_the_library() {
            let index = graph(&[
                ("src/lib.rs", "mod shared;"),
                ("src/main.rs", "fn main() {}"),
                ("src/shared.rs", "pub fn value() {}"),
            ])
            .expect("the module graphs must resolve");

            let location = index
                .locate(&path("src/shared.rs"))
                .expect("the module must locate")
                .expect("the library must own the module");

            assert_eq!(location.target.kind, TargetKind::Library);
            assert_eq!(location.module.to_string(), "shared");
        }

        #[test]
        fn gives_a_binary_only_module_to_the_binary() {
            let index = graph(&[
                ("src/lib.rs", "pub fn value() {}"),
                ("src/main.rs", "mod command; fn main() {}"),
                ("src/command.rs", "pub fn run() {}"),
            ])
            .expect("the module graphs must resolve");

            let location = index
                .locate(&path("src/command.rs"))
                .expect("the module must locate")
                .expect("the binary must own the module");

            assert_eq!(location.target.kind, TargetKind::Binary);
            assert_eq!(location.module.to_string(), "command");
        }

        #[test]
        fn refuses_a_module_both_targets_declare() {
            let index = graph(&[
                ("src/lib.rs", "mod shared;"),
                ("src/main.rs", "mod shared; fn main() {}"),
                ("src/shared.rs", "pub fn value() {}"),
            ])
            .expect("the module graphs must resolve");

            let error = index
                .locate(&path("src/shared.rs"))
                .expect_err("multi-owned source must refuse");

            assert_eq!(error.class(), FailureClass::Discovery);
            assert!(error.to_string().contains("claimed by several targets"));
        }

        #[test]
        fn gives_each_root_to_its_exact_target() {
            let index = graph(&[
                ("src/lib.rs", "pub fn value() {}"),
                ("src/main.rs", "fn main() {}"),
            ])
            .expect("the module graphs must resolve");

            let library = index
                .locate(&path("src/lib.rs"))
                .expect("the root must locate")
                .expect("the library must own its root");
            let binary = index
                .locate(&path("src/main.rs"))
                .expect("the root must locate")
                .expect("the binary must own its root");

            assert_eq!(library.target.kind, TargetKind::Library);
            assert_eq!(binary.target.kind, TargetKind::Binary);
            assert!(library.module.is_root());
            assert!(binary.module.is_root());
        }

        #[test]
        fn follows_nested_out_of_file_modules() {
            let index = graph(&[
                ("src/lib.rs", "mod domain;"),
                ("src/main.rs", "fn main() {}"),
                ("src/domain.rs", "mod account;"),
                ("src/domain/account.rs", "pub fn id() {}"),
            ])
            .expect("the nested graph must resolve");

            let location = index
                .locate(&path("src/domain/account.rs"))
                .expect("the nested module must locate")
                .expect("the library must own the nested module");

            assert_eq!(location.target.kind, TargetKind::Library);
            assert_eq!(location.module.to_string(), "domain::account");
        }

        #[test]
        fn ignores_an_inactive_missing_module() {
            let index = graph(&[
                ("src/lib.rs", "#[cfg(windows)] mod windows_only;"),
                ("src/main.rs", "fn main() {}"),
            ])
            .expect("the inactive declaration must impose no source");

            assert_eq!(
                index
                    .locate(&path("src/windows_only.rs"))
                    .expect("the absent path must be unowned"),
                None
            );
        }

        #[test]
        fn refuses_an_unresolved_active_module() {
            let error = graph(&[
                ("src/lib.rs", "mod missing;"),
                ("src/main.rs", "fn main() {}"),
            ])
            .expect_err("an unresolved declaration must refuse");

            assert!(error.to_string().contains("resolves to neither"));
        }

        #[test]
        fn refuses_a_path_overridden_module() {
            let error = graph(&[
                ("src/lib.rs", "#[path = \"elsewhere.rs\"] mod shared;"),
                ("src/main.rs", "fn main() {}"),
                ("src/elsewhere.rs", "pub fn value() {}"),
            ])
            .expect_err("an unsupported path override must refuse");

            assert!(error.to_string().contains("unsupported path override"));
        }

        #[test]
        fn refuses_an_active_cfg_attr_path_override() {
            let error = graph(&[
                (
                    "src/lib.rs",
                    "#[cfg_attr(unix, path = \"elsewhere.rs\")] mod shared;",
                ),
                ("src/main.rs", "fn main() {}"),
                ("src/elsewhere.rs", "pub fn value() {}"),
            ])
            .expect_err("an active path override must refuse");

            assert!(error.to_string().contains("unsupported path override"));
        }

        #[test]
        fn ignores_an_unrelated_module_attribute() {
            graph(&[
                ("src/lib.rs", "#[allow(dead_code)] mod shared;"),
                ("src/main.rs", "fn main() {}"),
                ("src/shared.rs", "pub fn value() {}"),
            ])
            .expect("an unrelated attribute must preserve conventional resolution");
        }

        #[test]
        fn ignores_an_inactive_cfg_attr_path_override() {
            let index = graph(&[
                (
                    "src/lib.rs",
                    "#[cfg_attr(windows, path = \"elsewhere.rs\")] mod shared;",
                ),
                ("src/main.rs", "fn main() {}"),
                ("src/shared.rs", "pub fn value() {}"),
            ])
            .expect("an inactive override must preserve conventional resolution");

            let location = index
                .locate(&path("src/shared.rs"))
                .expect("the module must locate")
                .expect("the library must own the module");

            assert_eq!(location.target.kind, TargetKind::Library);
        }
    }

    mod path_overrides {
        use super::super::has_path_override;
        use super::{Configuration, TargetKind, source};
        use syn::ItemMod;

        /// One module declaration parsed from a complete source file.
        fn declaration(text: &str) -> ItemMod {
            syn::parse_str(text).expect("the declaration must parse")
        }

        /// The active fixture configuration.
        fn configuration() -> Configuration {
            Configuration::new(&["unix"], &[], &[]).expect("the configuration must validate")
        }

        #[test]
        fn ignores_an_empty_cfg_attr() {
            let overridden = has_path_override(
                &source("alpha", TargetKind::Library, "src/lib.rs"),
                &declaration("#[cfg_attr()] mod shared;"),
                &configuration(),
            )
            .expect("an empty cfg_attr must parse");
            assert!(!overridden);
        }

        #[test]
        fn refuses_an_unparseable_cfg_attr() {
            let error = has_path_override(
                &source("alpha", TargetKind::Library, "src/lib.rs"),
                &declaration("#[cfg_attr] mod shared;"),
                &configuration(),
            )
            .expect_err("an unparseable cfg_attr must refuse");
            assert!(error.to_string().contains("unusable cfg_attr"));
        }

        #[test]
        fn refuses_an_unsupported_cfg_attr_predicate() {
            let error = has_path_override(
                &source("alpha", TargetKind::Library, "src/lib.rs"),
                &declaration("#[cfg_attr(custom(unix), path = \"elsewhere.rs\")] mod shared;"),
                &configuration(),
            )
            .expect_err("an unsupported cfg_attr predicate must refuse");
            assert!(error.to_string().contains("unusable cfg_attr"));
        }
    }

    mod joined {
        use super::super::joined;
        use super::path;

        #[test]
        fn refuses_an_invalid_component() {
            let error = joined(&path("src"), "..").expect_err("a traversal must refuse");
            assert!(error.to_string().contains("module path"));
        }
    }

    mod new {
        use super::{ModuleIndex, TargetKind, path, source};

        #[test]
        fn records_only_exact_roots_before_graph_resolution() {
            let index = ModuleIndex::new(vec![source("alpha", TargetKind::Library, "src/lib.rs")])
                .expect("the index must build");

            assert_eq!(
                index
                    .locate(&path("src/model.rs"))
                    .expect("an undeclared path must be unowned"),
                None
            );
        }

        #[test]
        fn refuses_two_records_of_one_target() {
            let error = ModuleIndex::new(vec![
                source("alpha", TargetKind::Library, "src/lib.rs"),
                source("alpha", TargetKind::Library, "src/other.rs"),
            ])
            .expect_err("a repeated target must refuse");
            assert!(
                error.to_string().contains("more than once"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn keeps_targets_in_canonical_identity_order() {
            let index = ModuleIndex::new(vec![
                source("tool", TargetKind::Binary, "src/bin/tool.rs"),
                source("alpha", TargetKind::Library, "src/lib.rs"),
            ])
            .expect("the index must build");
            let names: Vec<&str> = index
                .targets()
                .map(|source| source.target.name.text())
                .collect();
            assert_eq!(names, vec!["alpha", "tool"]);
        }
    }
}
