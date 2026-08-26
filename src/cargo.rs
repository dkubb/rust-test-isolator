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
//! conventional `name.rs` and `name/mod.rs` rules or one active
//! explicit `path` attribute; declarations that do not resolve
//! uniquely refuse. This graph evidence matters for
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
/// Cargo metadata acquisition (ARCHITECTURE Section 7.1).
#[path = "cargo/metadata.rs"]
pub mod metadata;

/// Cargo configuration input capture.
#[path = "cargo/configuration.rs"]
pub mod configuration;

use crate::failure::FailureClass;
use crate::git::blob::{AcquiredSource, AcquiredSources, SourceProjectionFailure};
use crate::model::function::{
    CargoTarget, Error as FunctionError, Identifier, MAX_IDENTIFIER_BYTES, MAX_PATH_COMPONENTS,
    ModulePath, PackageName,
};
use crate::model::repository::{PathSegment, RepositoryPath};
use crate::source::config::{self, Activity, Configuration, attributes_activity};
use core::error;
use core::fmt;
use std::collections::BTreeMap;
use syn::ext::IdentExt as _;
use syn::punctuated::Punctuated;
use syn::{Expr, Item, ItemMod, Lit, Meta, Token};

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
    /// A successful path-specific source acquisition was rejected later.
    SourceProjection {
        /// The exact acquisition and later module-graph refusal.
        source: Box<SourceProjectionFailure<Self>>,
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

    /// Separates an exact path-specific acquisition from its later module
    /// graph refusal, or returns an ordinary refusal unchanged.
    ///
    /// # Errors
    ///
    /// Returns this ordinary refusal unchanged when it has no successful
    /// source acquisition to separate.
    #[inline]
    pub fn into_source_projection(self) -> Result<SourceProjectionFailure<Self>, Self> {
        match self {
            Self::SourceProjection { source } => Ok(*source),
            ordinary @ (Self::DuplicateTarget { .. }
            | Self::AmbiguousPath { .. }
            | Self::ModuleGraph { .. }) => Err(ordinary),
        }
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
            Self::SourceProjection { source } => write!(f, "{}", source.cause()),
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
            Self::SourceProjection { source } => Some(source.cause()),
            Self::DuplicateTarget { .. }
            | Self::AmbiguousPath { .. }
            | Self::ModuleGraph { .. } => None,
        }
    }
}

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
    /// `None` names the repository root.
    #[inline]
    #[must_use]
    pub fn module_directory(&self) -> Option<RepositoryPath> {
        match self.module_base()? {
            ModuleBase::RepositoryRoot => None,
            ModuleBase::Directory(path) => Some(path),
        }
    }

    /// The exact repository-root or directory base for conventional child
    /// modules.
    fn module_base(&self) -> Option<ModuleBase> {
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
        if components.is_empty() {
            Some(ModuleBase::RepositoryRoot)
        } else {
            RepositoryPath::parse(&components.join("/"))
                .map(ModuleBase::Directory)
                .ok()
        }
    }
}

/// One module-resolution base that represents repository root without an
/// invalid empty [`RepositoryPath`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModuleBase {
    /// The repository root.
    RepositoryRoot,
    /// One canonical repository-relative directory.
    Directory(RepositoryPath),
}

impl ModuleBase {
    /// Builds the exact directory containing one repository path.
    fn parent(path: &RepositoryPath) -> Self {
        path.parent().map_or(Self::RepositoryRoot, Self::Directory)
    }
}

/// One parser-origin logical module path that is valid Rust but cannot enter
/// the supported [`ModulePath`] model's exact grammar or bounds.
///
/// Construction remains inside this adapter, so every inhabitant came from a
/// successfully parsed non-empty logical module identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnsupportedModulePath {
    /// Exact parser renderings, including any raw prefix, in logical order.
    components: Vec<String>,
}

impl UnsupportedModulePath {
    /// The exact parser-origin logical components.
    #[inline]
    #[must_use]
    pub fn components(&self) -> &[String] {
        &self.components
    }
}

impl fmt::Display for UnsupportedModulePath {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.components.join("::"))
    }
}

/// The closed logical-module ownership of one located source file.
#[expect(
    clippy::exhaustive_enums,
    reason = "discovery must handle both supported and explicitly unsupported logical ownership"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LocatedModule {
    /// A logical path admitted by the function-identity model.
    Supported(ModulePath),
    /// Valid parser-origin identity outside the exact model projection.
    Unsupported(UnsupportedModulePath),
}

impl LocatedModule {
    /// The supported model path, when this ownership can identify functions.
    #[inline]
    #[must_use]
    pub const fn supported(&self) -> Option<&ModulePath> {
        match self {
            Self::Supported(path) => Some(path),
            Self::Unsupported(_) => None,
        }
    }

    /// The exact unsupported parser-origin identity, when present.
    #[inline]
    #[must_use]
    pub const fn unsupported(&self) -> Option<&UnsupportedModulePath> {
        match self {
            Self::Supported(_) => None,
            Self::Unsupported(path) => Some(path),
        }
    }

    /// Whether this is the supported target-root module.
    #[inline]
    #[must_use]
    pub const fn is_root(&self) -> bool {
        match self {
            Self::Supported(path) => path.is_root(),
            Self::Unsupported(_) => false,
        }
    }

    /// Appends one successfully parsed logical identifier without widening
    /// [`Identifier`]'s grammar or bounds.
    #[expect(
        clippy::single_call_fn,
        reason = "the named production projection is injected into recursive traversal"
    )]
    fn extended(&self, identifier: &syn::Ident) -> Result<Self, FunctionError> {
        self.extended_with(identifier.to_string(), Identifier::parse, ModulePath::new)
    }

    /// Appends one rendered parser identity through injected model projections.
    fn extended_with(
        &self,
        rendered: String,
        identifier: fn(&str) -> Result<Identifier, FunctionError>,
        module_path: fn(Vec<Identifier>) -> Result<ModulePath, FunctionError>,
    ) -> Result<Self, FunctionError> {
        match self {
            Self::Supported(path) => {
                let unsupported = || {
                    let mut components: Vec<String> =
                        path.components().iter().map(ToString::to_string).collect();
                    components.push(rendered.clone());
                    Self::Unsupported(UnsupportedModulePath { components })
                };
                if !rendered.is_ascii() || rendered.starts_with("r#") {
                    return Ok(unsupported());
                }
                let Some(parsed) = retain_model_bound(
                    identifier(&rendered),
                    "identifier length",
                    MAX_IDENTIFIER_BYTES,
                )?
                else {
                    return Ok(unsupported());
                };
                let mut components = path.components().to_vec();
                components.push(parsed);
                let Some(module) = retain_model_bound(
                    module_path(components),
                    "module path depth",
                    MAX_PATH_COMPONENTS,
                )?
                else {
                    return Ok(unsupported());
                };
                Ok(Self::Supported(module))
            }
            Self::Unsupported(path) => {
                let mut components = path.components.clone();
                components.push(rendered);
                Ok(Self::Unsupported(UnsupportedModulePath { components }))
            }
        }
    }
}

/// Retains a successful model projection, converts only its exact requested
/// bound into an unsupported result, and propagates every other failure.
fn retain_model_bound<T>(
    projection: Result<T, FunctionError>,
    domain: &'static str,
    limit: usize,
) -> Result<Option<T>, FunctionError> {
    match projection {
        Ok(value) => Ok(Some(value)),
        Err(FunctionError::TooLong {
            domain: found,
            limit: found_limit,
            length,
        }) if found == domain && found_limit == limit && length > found_limit => Ok(None),
        Err(failure) => Err(failure),
    }
}

impl From<ModulePath> for LocatedModule {
    #[inline]
    fn from(path: ModulePath) -> Self {
        Self::Supported(path)
    }
}

impl fmt::Display for LocatedModule {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Supported(path) => write!(f, "{path}"),
            Self::Unsupported(path) => write!(f, "{path}"),
        }
    }
}

/// One located source path: the target that compiles it and the logical module
/// ownership it carries.
#[expect(
    clippy::exhaustive_structs,
    reason = "a location is exactly its target and logical module ownership: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Location {
    /// The Cargo target that compiles the path.
    pub target: CargoTarget,
    /// The supported or explicitly unsupported logical module ownership.
    pub module: LocatedModule,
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
    /// Successful source acquisitions that proved each exact claim.
    /// Metadata-only roots have no entry until a source graph is resolved.
    provenance: BTreeMap<RepositoryPath, AcquiredSources>,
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
        let mut provenance = BTreeMap::new();
        for source in keyed.values() {
            claim(
                &mut claims,
                &mut provenance,
                source.root.clone(),
                Location {
                    target: source.target.clone(),
                    module: ModulePath::default().into(),
                },
                None,
            );
        }
        Ok(Self {
            targets: keyed,
            claims,
            provenance,
        })
    }

    /// Resolves exact source ownership from each target's Rust module
    /// graph on both captured source sides.
    ///
    /// The current root is mandatory because Cargo reported it for the
    /// current workspace. A missing historical root means the target
    /// did not exist on that side. Every active out-of-file `mod`
    /// declaration must resolve to exactly one conventional or
    /// explicitly attributed module file; undecidable gates refuse.
    ///
    /// # Errors
    ///
    /// Returns an error for duplicate targets or any unusable module
    /// graph.
    #[inline]
    pub fn from_sources<'configuration>(
        targets: Vec<SourceTarget>,
        before: &dyn Fn(&RepositoryPath) -> Option<String>,
        after: &dyn Fn(&RepositoryPath) -> Option<String>,
        configuration: &dyn Fn(&PackageName) -> Option<&'configuration Configuration>,
    ) -> Result<Self, Error> {
        Self::from_acquired_sources(
            targets,
            &|path| Some(AcquiredSource::unobserved(path.clone(), before(path))),
            &|path| Some(AcquiredSource::unobserved(path.clone(), after(path))),
            configuration,
        )
    }

    /// Resolves exact source ownership from each target's current Rust module
    /// graph without inventing a historical side.
    ///
    /// # Errors
    ///
    /// Returns an error for duplicate targets or any unusable current module
    /// graph.
    #[inline]
    pub fn from_current_sources<'configuration>(
        targets: Vec<SourceTarget>,
        current: &dyn Fn(&RepositoryPath) -> Option<String>,
        configuration: &dyn Fn(&PackageName) -> Option<&'configuration Configuration>,
    ) -> Result<Self, Error> {
        Self::from_current_acquired_sources(
            targets,
            &|path| Some(AcquiredSource::unobserved(path.clone(), current(path))),
            configuration,
        )
    }

    /// Resolves current source ownership while retaining each successful
    /// path-specific acquisition through later module-graph projection.
    ///
    /// `None` from the reader means the source boundary itself refused and its
    /// owner retained that refusal separately. An acquired absent value is
    /// distinct and proves that the current snapshot has no source at the path.
    ///
    /// # Errors
    ///
    /// Returns an error for duplicate targets or any unusable current module
    /// graph.
    #[inline]
    pub fn from_current_acquired_sources<'configuration>(
        targets: Vec<SourceTarget>,
        current: &dyn Fn(&RepositoryPath) -> Option<AcquiredSource>,
        configuration: &dyn Fn(&PackageName) -> Option<&'configuration Configuration>,
    ) -> Result<Self, Error> {
        Self::from_acquired_sides(targets, None, current, configuration)
    }

    /// Resolves exact source ownership while retaining each successful
    /// path-specific acquisition through later module-graph projection.
    ///
    /// `None` from either reader means the source boundary itself refused and
    /// its owner retained that refusal separately. An acquired absent value is
    /// distinct and proves that Git successfully found no source at the path.
    ///
    /// # Errors
    ///
    /// Returns an error for duplicate targets or any unusable module graph.
    #[inline]
    pub fn from_acquired_sources<'configuration>(
        targets: Vec<SourceTarget>,
        before: &dyn Fn(&RepositoryPath) -> Option<AcquiredSource>,
        after: &dyn Fn(&RepositoryPath) -> Option<AcquiredSource>,
        configuration: &dyn Fn(&PackageName) -> Option<&'configuration Configuration>,
    ) -> Result<Self, Error> {
        Self::from_acquired_sides(targets, Some(before), after, configuration)
    }

    /// Resolves one optional historical graph and one required current graph.
    fn from_acquired_sides<'configuration>(
        targets: Vec<SourceTarget>,
        before: Option<&SourceReader<'_>>,
        current: &SourceReader<'_>,
        configuration: &dyn Fn(&PackageName) -> Option<&'configuration Configuration>,
    ) -> Result<Self, Error> {
        let mut index = Self::new(targets)?;
        let mut claims = index.claims.clone();
        let mut provenance = index.provenance.clone();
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
            if let Some(reader) = before
                && let Some(acquisition) = reader(&source.root)
                && acquisition.text().is_some()
            {
                resolve_graph(
                    source,
                    &acquisition,
                    reader,
                    configured,
                    &mut claims,
                    &mut provenance,
                )?;
            }
            let acquisition = current(&source.root).ok_or_else(|| Error::ModuleGraph {
                target: target.clone(),
                detail: format!("current root {} has no UTF-8 source", source.root),
            })?;
            resolve_graph(
                source,
                &acquisition,
                current,
                configured,
                &mut claims,
                &mut provenance,
            )?;
        }
        index.claims = claims;
        index.provenance = provenance;
        Ok(index)
    }

    /// Every exact source path and its unique location in canonical path
    /// order.
    ///
    /// # Errors
    ///
    /// An item is an error when several targets claim that source path.
    #[inline]
    pub(crate) fn source_locations(
        &self,
    ) -> impl Iterator<Item = Result<(&RepositoryPath, Location), Error>> {
        self.claims.iter().map(|(path, found)| {
            unique_location(path, found, self.provenance.get(path)).map(|location| (path, location))
        })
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
        unique_location(path, found, self.provenance.get(path)).map(Some)
    }
}

/// Resolves one non-empty source claim to exactly one location.
fn unique_location(
    path: &RepositoryPath,
    found: &[Location],
    provenance: Option<&AcquiredSources>,
) -> Result<Location, Error> {
    let [location] = found else {
        let cause = Error::AmbiguousPath {
            path: path.clone(),
            candidates: found
                .iter()
                .map(|location| location.target.to_string())
                .collect(),
        };
        return Err(match provenance {
            Some(acquisitions) => Error::SourceProjection {
                source: Box::new(acquisitions.clone().refused(cause)),
            },
            None => cause,
        });
    };
    Ok(location.clone())
}

/// One source reader that distinguishes boundary refusal from a successful
/// present or absent acquisition.
type SourceReader<'reader> = dyn Fn(&RepositoryPath) -> Option<AcquiredSource> + 'reader;

/// Attaches one later module-graph refusal to the exact source acquisition it
/// rejected.
fn projected(acquisition: AcquiredSource, cause: Error) -> Error {
    Error::SourceProjection {
        source: Box::new(acquisition.refused(cause)),
    }
}

/// Resolves one target root and every active module it declares.
fn resolve_graph(
    source: &SourceTarget,
    acquisition: &AcquiredSource,
    read: &SourceReader<'_>,
    configuration: &Configuration,
    claims: &mut BTreeMap<RepositoryPath, Vec<Location>>,
    provenance: &mut BTreeMap<RepositoryPath, AcquiredSources>,
) -> Result<(), Error> {
    let target = source.target.to_string();
    let text = acquisition.text().ok_or_else(|| {
        projected(
            acquisition.clone(),
            Error::ModuleGraph {
                target: target.clone(),
                detail: format!("current root {} has no UTF-8 source", source.root),
            },
        )
    })?;
    let parsed = syn::parse_file(text).map_err(|failure| {
        projected(
            acquisition.clone(),
            Error::ModuleGraph {
                target: target.clone(),
                detail: format!("root {} did not parse: {failure}", source.root),
            },
        )
    })?;
    claim(
        claims,
        provenance,
        source.root.clone(),
        Location {
            target: source.target.clone(),
            module: ModulePath::default().into(),
        },
        Some(acquisition),
    );
    let attributed = ModuleBase::parent(&source.root);
    let conventional = source.module_base().ok_or_else(|| {
        projected(
            acquisition.clone(),
            Error::ModuleGraph {
                target,
                detail: format!("root {} has no module directory", source.root),
            },
        )
    })?;
    let directories = ModuleDirectories {
        conventional,
        attributed,
    };
    let root = LocatedModule::from(ModulePath::default());
    walk_modules(
        source,
        &parsed.items,
        &directories,
        &root,
        acquisition,
        read,
        configuration,
        claims,
        provenance,
        LocatedModule::extended,
    )
}

/// The two path bases one declaring module carries.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ModuleDirectories {
    /// The base for conventional `name.rs` and `name/mod.rs` children.
    conventional: ModuleBase,
    /// The source-directory base for an applied `path` attribute.
    attributed: ModuleBase,
}

/// Walks explicit module declarations below one declaring module.
#[expect(
    clippy::too_many_arguments,
    reason = "module traversal carries its target, source, logical bases, readers, configuration, claims, and provenance"
)]
fn walk_modules(
    source: &SourceTarget,
    items: &[Item],
    directories: &ModuleDirectories,
    module: &LocatedModule,
    acquisition: &AcquiredSource,
    read: &SourceReader<'_>,
    configuration: &Configuration,
    claims: &mut BTreeMap<RepositoryPath, Vec<Location>>,
    provenance: &mut BTreeMap<RepositoryPath, AcquiredSources>,
    extend: fn(&LocatedModule, &syn::Ident) -> Result<LocatedModule, FunctionError>,
) -> Result<(), Error> {
    for item in items {
        let Item::Mod(declaration) = item else {
            continue;
        };
        let overridden = path_override(source, declaration, configuration)
            .map_err(|cause| projected(acquisition.clone(), cause))?;
        let activity =
            attributes_activity(&declaration.attrs, configuration).map_err(|failure| {
                projected(
                    acquisition.clone(),
                    graph_error(
                        source,
                        format!(
                            "module {} has an unusable gate: {failure}",
                            declaration.ident
                        ),
                    ),
                )
            })?;
        match activity {
            Activity::Inactive => continue,
            Activity::Unknown => {
                return Err(projected(
                    acquisition.clone(),
                    graph_error(
                        source,
                        format!("module {} has an undecidable gate", declaration.ident),
                    ),
                ));
            }
            Activity::Active => {}
        }
        let nested = nested_module(
            source,
            declaration,
            acquisition,
            extend(module, &declaration.ident),
        )?;
        let physical = declaration.ident.unraw().to_string();
        match &declaration.content {
            Some((_brace, nested_items)) => {
                let nested_directory = overridden
                    .as_deref()
                    .map_or_else(
                        || joined(&directories.conventional, &physical),
                        |path| resolve_path(&directories.attributed, path),
                    )
                    .map_err(|cause| projected(acquisition.clone(), cause))?;
                let nested_directories = ModuleDirectories {
                    conventional: ModuleBase::Directory(nested_directory.clone()),
                    attributed: ModuleBase::Directory(nested_directory),
                };
                walk_modules(
                    source,
                    nested_items,
                    &nested_directories,
                    &nested,
                    acquisition,
                    read,
                    configuration,
                    claims,
                    provenance,
                    extend,
                )?;
            }
            None => resolve_external(
                source,
                declaration,
                directories,
                &nested,
                acquisition,
                read,
                configuration,
                claims,
                provenance,
                overridden.as_deref(),
                extend,
            )?,
        }
    }
    Ok(())
}

/// Retains one nested logical projection or attaches an unexpected model
/// refusal to the exact source acquisition that produced it.
#[expect(
    clippy::single_call_fn,
    reason = "the named projection boundary admits direct fail-closed provenance oracles"
)]
fn nested_module(
    source: &SourceTarget,
    declaration: &ItemMod,
    acquisition: &AcquiredSource,
    nested: Result<LocatedModule, FunctionError>,
) -> Result<LocatedModule, Error> {
    nested.map_err(|failure| {
        projected(
            acquisition.clone(),
            graph_error(
                source,
                format!("module {} is unusable: {failure}", declaration.ident),
            ),
        )
    })
}

/// The one active source-path override an attributed module applies.
#[expect(
    clippy::single_call_fn,
    reason = "the walker delegates attributed-path parsing to one focused policy function"
)]
fn path_override(
    source: &SourceTarget,
    declaration: &ItemMod,
    configuration: &Configuration,
) -> Result<Option<String>, Error> {
    let mut found = None;
    for attribute in &declaration.attrs {
        if attribute.path().is_ident("path") {
            if found.is_some() {
                return Err(graph_error(
                    source,
                    format!(
                        "module {} has several active path overrides",
                        declaration.ident
                    ),
                ));
            }
            found = Some(path_value(source, declaration, &attribute.meta)?);
            continue;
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
        let predicate = arguments.first().ok_or_else(|| {
            graph_error(
                source,
                format!("module {} has an empty cfg_attr", declaration.ident),
            )
        })?;
        let activity = config::evaluate(predicate, configuration).map_err(|failure| {
            graph_error(
                source,
                format!(
                    "module {} has an unusable cfg_attr: {failure}",
                    declaration.ident
                ),
            )
        })?;
        if activity == Activity::Unknown {
            return Err(graph_error(
                source,
                format!("module {} has an undecidable cfg_attr", declaration.ident),
            ));
        }
        if activity == Activity::Inactive {
            continue;
        }
        for applied in arguments.iter().skip(1) {
            if !applied.path().is_ident("path") {
                continue;
            }
            if found.is_some() {
                return Err(graph_error(
                    source,
                    format!(
                        "module {} has several active path overrides",
                        declaration.ident
                    ),
                ));
            }
            found = Some(path_value(source, declaration, applied)?);
        }
    }
    Ok(found)
}

/// The string literal carried by one `path` attribute.
fn path_value(source: &SourceTarget, declaration: &ItemMod, meta: &Meta) -> Result<String, Error> {
    let Meta::NameValue(value) = meta else {
        return Err(graph_error(
            source,
            format!(
                "module {} has a path attribute that is not a name-value pair",
                declaration.ident
            ),
        ));
    };
    let Expr::Lit(expression) = &value.value else {
        return Err(graph_error(
            source,
            format!(
                "module {} has a path attribute that is not a string literal",
                declaration.ident
            ),
        ));
    };
    let Lit::Str(path) = &expression.lit else {
        return Err(graph_error(
            source,
            format!(
                "module {} has a path attribute that is not a string literal",
                declaration.ident
            ),
        ));
    };
    Ok(path.value())
}

/// Resolves one out-of-file module declaration to exactly one source.
#[expect(
    clippy::too_many_arguments,
    reason = "external resolution carries the declaration, both source bases, logical identity, reader, configuration, and claims"
)]
#[expect(
    clippy::single_call_fn,
    reason = "the walker delegates out-of-file declarations to one focused resolver"
)]
#[expect(
    clippy::too_many_lines,
    reason = "external resolution keeps path choice, exact acquisition, parsing, claim, and recursive traversal in one causal sequence"
)]
fn resolve_external(
    source: &SourceTarget,
    declaration: &ItemMod,
    directories: &ModuleDirectories,
    module: &LocatedModule,
    declaring: &AcquiredSource,
    read: &SourceReader<'_>,
    configuration: &Configuration,
    claims: &mut BTreeMap<RepositoryPath, Vec<Location>>,
    provenance: &mut BTreeMap<RepositoryPath, AcquiredSources>,
    overridden: Option<&str>,
    extend: fn(&LocatedModule, &syn::Ident) -> Result<LocatedModule, FunctionError>,
) -> Result<(), Error> {
    let physical = declaration.ident.unraw().to_string();
    let (path, acquisition, text) = if let Some(value) = overridden {
        let path = resolve_path(&directories.attributed, value)
            .map_err(|cause| projected(declaring.clone(), cause))?;
        let acquisition = read(&path).ok_or_else(|| {
            graph_error(
                source,
                format!("module {} does not resolve to {path}", declaration.ident),
            )
        })?;
        let Some(text) = acquisition.text().map(str::to_owned) else {
            let mut acquisitions = AcquiredSources::one(declaring.clone());
            acquisitions.push(acquisition);
            return Err(Error::SourceProjection {
                source: Box::new(acquisitions.refused(graph_error(
                    source,
                    format!("module {} does not resolve to {path}", declaration.ident),
                ))),
            });
        };
        (path, acquisition, text)
    } else {
        let nested_directory = joined(&directories.conventional, &physical)
            .map_err(|cause| projected(declaring.clone(), cause))?;
        let flat = joined(&directories.conventional, &format!("{physical}.rs"))
            .map_err(|cause| projected(declaring.clone(), cause))?;
        let rooted = joined(&ModuleBase::Directory(nested_directory), "mod.rs")
            .map_err(|cause| projected(declaring.clone(), cause))?;
        let flat_source = read(&flat);
        let rooted_source = read(&rooted);
        match (flat_source, rooted_source) {
            (Some(flat_acquisition), Some(rooted_acquisition)) => match (
                flat_acquisition.text().map(str::to_owned),
                rooted_acquisition.text().map(str::to_owned),
            ) {
                (Some(text), None) => (flat, flat_acquisition, text),
                (None, Some(text)) => (rooted, rooted_acquisition, text),
                (flat_text, _rooted_text) => {
                    let relation = if flat_text.is_some() {
                        "both"
                    } else {
                        "neither"
                    };
                    let mut acquisitions = AcquiredSources::one(declaring.clone());
                    acquisitions.push(flat_acquisition);
                    acquisitions.push(rooted_acquisition);
                    return Err(Error::SourceProjection {
                        source: Box::new(acquisitions.refused(graph_error(
                            source,
                            format!(
                                "module {} resolves to {relation} {flat} and {rooted}",
                                declaration.ident
                            ),
                        ))),
                    });
                }
            },
            (None, _) | (_, None) => {
                return Err(graph_error(
                    source,
                    format!(
                        "module {} resolves to neither {flat} nor {rooted}",
                        declaration.ident
                    ),
                ));
            }
        }
    };
    let parsed = syn::parse_file(&text).map_err(|failure| {
        projected(
            acquisition.clone(),
            graph_error(
                source,
                format!("module source {path} did not parse: {failure}"),
            ),
        )
    })?;
    claim(
        claims,
        provenance,
        path.clone(),
        Location {
            target: source.target.clone(),
            module: module.clone(),
        },
        Some(&acquisition),
    );
    let attributed = ModuleBase::parent(&path);
    let conventional = child_module_directory(&path, &attributed, &physical)
        .map_err(|cause| projected(acquisition.clone(), cause))?;
    let nested_directories = ModuleDirectories {
        conventional,
        attributed,
    };
    walk_modules(
        source,
        &parsed.items,
        &nested_directories,
        module,
        &acquisition,
        read,
        configuration,
        claims,
        provenance,
        extend,
    )
}

/// The directory where one source file resolves an explicit path.
/// The directory where one source file resolves conventional children.
#[expect(
    clippy::single_call_fn,
    reason = "external resolution computes each loaded source's conventional child base once"
)]
fn child_module_directory(
    path: &RepositoryPath,
    directory: &ModuleBase,
    module: &str,
) -> Result<ModuleBase, Error> {
    match stem(path.last_segment().text()) {
        Some(name) if DIRECTORY_OWNING_STEMS.contains(&name) => Ok(directory.clone()),
        Some(_) | None => joined(directory, module).map(ModuleBase::Directory),
    }
}

/// Resolves a relative attribute path without letting it escape the repository.
fn resolve_path(directory: &ModuleBase, path: &str) -> Result<RepositoryPath, Error> {
    let mut components: Vec<&str> = match directory {
        ModuleBase::RepositoryRoot => Vec::new(),
        ModuleBase::Directory(base_path) => base_path.segments().map(PathSegment::text).collect(),
    };
    if path.starts_with('/') || path.contains('\\') {
        return Err(Error::ModuleGraph {
            target: "module resolver".to_owned(),
            detail: format!("module path {path} is not repository-relative"),
        });
    }
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if components.pop().is_none() {
                    return Err(Error::ModuleGraph {
                        target: "module resolver".to_owned(),
                        detail: format!("module path {path} escapes the repository"),
                    });
                }
            }
            other => components.push(other),
        }
    }
    RepositoryPath::parse(&components.join("/")).map_err(|failure| Error::ModuleGraph {
        target: "module resolver".to_owned(),
        detail: format!("module path {path} is unusable: {failure}"),
    })
}

/// Appends one safe repository path component.
fn joined(directory: &ModuleBase, component: &str) -> Result<RepositoryPath, Error> {
    let path = match directory {
        ModuleBase::RepositoryRoot => component.to_owned(),
        ModuleBase::Directory(base_path) => format!("{base_path}/{component}"),
    };
    RepositoryPath::parse(&path).map_err(|failure| Error::ModuleGraph {
        target: "module resolver".to_owned(),
        detail: format!("module path {path} is unusable: {failure}"),
    })
}

/// Records one target claim exactly once across both source sides.
fn claim(
    claims: &mut BTreeMap<RepositoryPath, Vec<Location>>,
    provenance: &mut BTreeMap<RepositoryPath, AcquiredSources>,
    path: RepositoryPath,
    location: Location,
    acquisition: Option<&AcquiredSource>,
) {
    let owners = claims.entry(path.clone()).or_default();
    if !owners.contains(&location) {
        owners.push(location);
        owners.sort();
    }
    if let Some(acquired) = acquisition {
        match provenance.get_mut(&path) {
            Some(retained) => retained.push(acquired.clone()),
            None => {
                provenance.insert(path, AcquiredSources::one(acquired.clone()));
            }
        }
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

    /// One valid repository path with exactly the requested byte length.
    fn long_path(length: usize) -> RepositoryPath {
        let full = length.div_euclid(256);
        let remainder = length.rem_euclid(256);
        let mut segments = vec!["a".repeat(255); full];
        if remainder > 0 {
            segments.push("a".repeat(remainder));
        }
        path(&segments.join("/"))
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
        let read = |file: &RepositoryPath| sources.get(&file.to_string()).cloned();
        let configured = |_package: &PackageName| Some(&configuration);
        ModuleIndex::from_sources(targets, &read, &read, &configured)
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

    mod located_module {
        use super::super::{LocatedModule, UnsupportedModulePath};
        use crate::model::function::{Error, Identifier, MAX_IDENTIFIER_BYTES, ModulePath};

        #[test]
        fn extends_a_supported_logical_module_inside_the_model() {
            let root = LocatedModule::from(ModulePath::default());
            let identifier: syn::Ident =
                syn::parse_str("model").expect("the supported identifier must parse");

            let module = root
                .extended_with(identifier.to_string(), Identifier::parse, ModulePath::new)
                .expect("the supported module must extend");

            assert_eq!(
                module.supported().map(ToString::to_string),
                Some("model".to_owned())
            );
            assert!(module.unsupported().is_none());
        }

        #[test]
        fn retains_a_parser_origin_identifier_beyond_the_model_bound() {
            let root = LocatedModule::from(ModulePath::default());
            let length = MAX_IDENTIFIER_BYTES
                .checked_add(1)
                .expect("the model bound must permit a boundary witness");
            let rendered = "a".repeat(length);
            let identifier: syn::Ident = syn::parse_str(&rendered)
                .expect("the overlong identifier remains valid Rust syntax");

            let module = root
                .extended_with(identifier.to_string(), Identifier::parse, ModulePath::new)
                .expect("the parser-origin module must remain traversable");

            assert_eq!(
                module.unsupported().map(UnsupportedModulePath::components),
                Some([rendered].as_slice())
            );
            assert!(module.supported().is_none());
        }

        #[test]
        fn propagates_each_injected_nonmatching_model_projection_failure() {
            fn identifier_failure(_rendered: &str) -> Result<Identifier, Error> {
                Err(Error::Malformed {
                    domain: "identifier",
                    detail: "unexpected identifier drift".to_owned(),
                })
            }
            fn module_failure(_components: Vec<Identifier>) -> Result<ModulePath, Error> {
                Err(Error::Malformed {
                    domain: "module path",
                    detail: "unexpected module drift".to_owned(),
                })
            }
            let root = LocatedModule::from(ModulePath::default());
            let observed = [
                root.extended_with("model".to_owned(), identifier_failure, ModulePath::new)
                    .expect_err("an unexpected identifier failure must propagate"),
                root.extended_with("model".to_owned(), Identifier::parse, module_failure)
                    .expect_err("an unexpected module failure must propagate"),
            ];

            assert_eq!(
                observed,
                [
                    Error::Malformed {
                        domain: "identifier",
                        detail: "unexpected identifier drift".to_owned(),
                    },
                    Error::Malformed {
                        domain: "module path",
                        detail: "unexpected module drift".to_owned(),
                    },
                ]
            );
        }

        #[test]
        fn exposes_every_unsupported_logical_projection() {
            let root = LocatedModule::from(ModulePath::default());
            let identifier: syn::Ident =
                syn::parse_str("r#type").expect("the raw identifier must parse");

            let module = root
                .extended_with(identifier.to_string(), Identifier::parse, ModulePath::new)
                .expect("the raw module must remain representable");
            let unsupported = module
                .unsupported()
                .expect("the raw module must be explicitly unsupported");
            let observed = (
                unsupported.components().to_vec(),
                module.is_root(),
                module.to_string(),
            );

            assert_eq!(
                observed,
                (vec!["r#type".to_owned()], false, "r#type".to_owned())
            );
        }
    }

    mod nested_module {
        use super::super::{Error, LocatedModule, ModuleBase, ModuleDirectories, walk_modules};
        use super::{Configuration, TargetKind, path, source};
        use crate::git::blob::AcquiredSource;
        use crate::model::function::{Error as FunctionError, ModulePath};
        use crate::model::repository::RepositoryPath;
        use std::collections::BTreeMap;

        #[test]
        fn module_walk_propagates_an_injected_model_failure_with_its_acquisition() {
            fn extension_failure(
                _module: &LocatedModule,
                _identifier: &syn::Ident,
            ) -> Result<LocatedModule, FunctionError> {
                Err(FunctionError::Malformed {
                    domain: "identifier",
                    detail: "unexpected parser drift".to_owned(),
                })
            }
            let target = source("alpha", TargetKind::Library, "src/lib.rs");
            let acquisition =
                AcquiredSource::unobserved(path("src/lib.rs"), Some("mod child;".to_owned()));
            let parsed = syn::parse_file("mod child;").expect("the source file must parse");
            let directory = ModuleBase::Directory(path("src"));
            let directories = ModuleDirectories {
                conventional: directory.clone(),
                attributed: directory,
            };
            let read = |_path: &RepositoryPath| None;
            let configuration =
                Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
            let mut claims = BTreeMap::new();
            let mut provenance = BTreeMap::new();

            let error = walk_modules(
                &target,
                &parsed.items,
                &directories,
                &LocatedModule::from(ModulePath::default()),
                &acquisition,
                &read,
                &configuration,
                &mut claims,
                &mut provenance,
                extension_failure,
            )
            .expect_err("an unexpected logical projection failure must refuse");
            let projection = error
                .into_source_projection()
                .expect("the refusal must retain its exact acquisition");

            assert_eq!(projection.acquisitions().as_single(), Some(&acquisition));
            assert_eq!(
                projection.cause(),
                &Error::ModuleGraph {
                    target: "alpha:lib:alpha".to_owned(),
                    detail:
                        "module child is unusable: identifier is malformed: unexpected parser drift"
                            .to_owned(),
                }
            );
        }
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
        use crate::git::blob::AcquiredSource;
        use crate::model::function::PackageName;
        use crate::model::repository::RepositoryPath;
        use crate::source::config::Configuration;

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

        #[test]
        fn ambiguous_claim_retains_every_distinct_acquisition() {
            let configuration =
                Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
            let before = |source_path: &RepositoryPath| {
                Some(AcquiredSource::unobserved(
                    source_path.clone(),
                    Some("pub fn before() {}".to_owned()),
                ))
            };
            let after = |source_path: &RepositoryPath| {
                Some(AcquiredSource::unobserved(
                    source_path.clone(),
                    Some("pub fn after() {}".to_owned()),
                ))
            };
            let configured = |_package: &PackageName| Some(&configuration);
            let index = super::super::ModuleIndex::from_acquired_sources(
                vec![
                    source("first", TargetKind::Library, "src/lib.rs"),
                    source("second", TargetKind::Library, "src/lib.rs"),
                ],
                &before,
                &after,
                &configured,
            )
            .expect("distinct targets may jointly claim one source");

            let error = index
                .locate(&path("src/lib.rs"))
                .expect_err("the ambiguous source must refuse");
            let projection = error
                .into_source_projection()
                .expect("the ambiguity must retain its acquisitions");
            let texts: Vec<_> = projection
                .acquisitions()
                .iter()
                .map(|acquisition| acquisition.text())
                .collect();

            assert_eq!(
                texts,
                [Some("pub fn before() {}"), Some("pub fn after() {}")]
            );
        }
    }

    mod module_index {
        mod from_sources {
            use super::super::super::Error;
            use super::super::{
                Configuration, ModuleIndex, PackageName, TargetKind, graph, long_path, path,
                resolved, source,
            };
            use crate::failure::FailureClass;
            use crate::git::blob::{AcquiredSource, AcquiredSourceCalls};
            use crate::model::function::MAX_PATH_COMPONENTS;
            use crate::model::repository::RepositoryPath;
            use core::error::Error as _;
            use std::collections::BTreeMap;

            #[test]
            fn resolves_the_current_graph_without_a_historical_reader() {
                let sources = BTreeMap::from([
                    ("src/lib.rs".to_owned(), "mod model;".to_owned()),
                    ("src/model.rs".to_owned(), "pub fn current() {}".to_owned()),
                ]);
                let configuration =
                    Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
                let read = |file: &RepositoryPath| sources.get(&file.to_string()).cloned();
                let configured = |_package: &PackageName| Some(&configuration);

                let index = ModuleIndex::from_current_sources(
                    vec![source("alpha", TargetKind::Library, "src/lib.rs")],
                    &read,
                    &configured,
                )
                .expect("the current graph must resolve");
                let paths = index
                    .source_locations()
                    .map(|location| {
                        location
                            .map(|(source_path, _location)| source_path.to_string())
                            .expect("every current source must locate")
                    })
                    .collect::<Vec<_>>();

                assert_eq!(paths, ["src/lib.rs", "src/model.rs"]);
            }

            #[test]
            fn current_graph_ambiguity_retains_one_current_acquisition() {
                let configuration =
                    Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
                let read = |source_path: &RepositoryPath| {
                    Some(AcquiredSource::unobserved(
                        source_path.clone(),
                        Some("pub fn current() {}".to_owned()),
                    ))
                };
                let configured = |_package: &PackageName| Some(&configuration);
                let index = ModuleIndex::from_current_acquired_sources(
                    vec![
                        source("first", TargetKind::Library, "src/lib.rs"),
                        source("second", TargetKind::Library, "src/lib.rs"),
                    ],
                    &read,
                    &configured,
                )
                .expect("distinct targets may jointly claim one current source");

                let error = index
                    .locate(&path("src/lib.rs"))
                    .expect_err("the current source must remain ambiguous");
                let projection = error
                    .into_source_projection()
                    .expect("the ambiguity must retain the current acquisition");

                assert_eq!(projection.acquisitions().iter().count(), 1);
                assert_eq!(
                    projection
                        .acquisitions()
                        .as_single()
                        .expect("one acquisition must remain")
                        .text(),
                    Some("pub fn current() {}")
                );
            }

            #[test]
            fn retains_each_root_context_refusal() {
                let target = source("alpha", TargetKind::Library, "src/lib.rs");
                let read = |_path: &RepositoryPath| Some("pub fn value() {}".to_owned());
                let no_configuration = |_package: &PackageName| None;
                let missing_configuration = ModuleIndex::from_sources(
                    vec![target.clone()],
                    &read,
                    &read,
                    &no_configuration,
                )
                .expect_err("a package without configuration must refuse");
                assert!(
                    missing_configuration
                        .to_string()
                        .contains("no effective configuration")
                );

                let configuration =
                    Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
                let configured = |_package: &PackageName| Some(&configuration);
                let absent = |_path: &RepositoryPath| None;
                let missing_current =
                    ModuleIndex::from_sources(vec![target.clone()], &absent, &absent, &configured)
                        .expect_err("a missing current root must refuse");
                assert!(missing_current.to_string().contains("current root"));

                let duplicate = ModuleIndex::from_sources(
                    vec![target.clone(), target],
                    &read,
                    &read,
                    &configured,
                )
                .expect_err("duplicate target identities must refuse");
                assert!(matches!(duplicate, Error::DuplicateTarget { .. }));

                let valid = |_path: &RepositoryPath| Some("pub fn value() {}".to_owned());
                let invalid = |_path: &RepositoryPath| Some("fn {".to_owned());
                let current_graph = ModuleIndex::from_sources(
                    vec![source("alpha", TargetKind::Library, "src/lib.rs")],
                    &valid,
                    &invalid,
                    &configured,
                )
                .expect_err("a malformed current graph must refuse");
                assert!(current_graph.to_string().contains("did not parse"));
            }

            #[test]
            fn retains_each_root_graph_refusal() {
                let malformed = graph(&[("src/lib.rs", "fn {"), ("src/main.rs", "fn main() {}")])
                    .expect_err("a malformed root must refuse");
                assert!(
                    malformed
                        .to_string()
                        .contains("root src/lib.rs did not parse")
                );

                let no_module_directory = super::super::resolved(
                    vec![source("alpha", TargetKind::Library, "src/lib.txt")],
                    &[("src/lib.txt", "pub fn value() {}")],
                )
                .expect_err("a non-Rust target root has no module directory");
                assert!(
                    no_module_directory
                        .to_string()
                        .contains("no module directory")
                );
            }

            #[test]
            fn resolves_repository_root_library_modules_and_nested_children() {
                let index = super::super::resolved(
                    vec![source("alpha", TargetKind::Library, "lib.rs")],
                    &[
                        ("lib.rs", "mod child; #[path = \"shared.rs\"] mod shared;"),
                        ("child.rs", "mod nested; pub fn value() {}"),
                        ("child/nested.rs", "pub fn nested() {}"),
                        ("shared.rs", "pub fn shared() {}"),
                    ],
                )
                .expect("a repository-root library graph must resolve");

                let child = index
                    .locate(&path("child.rs"))
                    .expect("the child path must locate")
                    .expect("the child module must be claimed");
                let nested = index
                    .locate(&path("child/nested.rs"))
                    .expect("the nested path must locate")
                    .expect("the nested module must be claimed");
                let shared = index
                    .locate(&path("shared.rs"))
                    .expect("the shared path must locate")
                    .expect("the shared module must be claimed");

                assert_eq!(child.module.to_string(), "child");
                assert_eq!(nested.module.to_string(), "child::nested");
                assert_eq!(shared.module.to_string(), "shared");
            }

            #[test]
            fn resolves_an_attributed_module_from_src_to_the_repository_root() {
                let index = super::super::resolved(
                    vec![source("alpha", TargetKind::Library, "src/lib.rs")],
                    &[
                        ("src/lib.rs", "#[path = \"../shared.rs\"] mod shared;"),
                        ("shared.rs", "pub fn value() {}"),
                    ],
                )
                .expect("a root-relative attributed module must resolve");

                let shared = index
                    .locate(&path("shared.rs"))
                    .expect("the shared path must locate")
                    .expect("the shared module must be claimed");

                assert_eq!(shared.module.to_string(), "shared");
            }

            #[test]
            fn retains_the_exact_acquired_root_rejected_by_parsing() {
                let target = source("alpha", TargetKind::Library, "src/lib.rs");
                let configuration =
                    Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
                let before = |_path: &RepositoryPath| None;
                let after = |path: &RepositoryPath| {
                    Some(AcquiredSource::unobserved(
                        path.clone(),
                        Some("fn {".to_owned()),
                    ))
                };
                let configured = |_package: &PackageName| Some(&configuration);

                let error =
                    ModuleIndex::from_acquired_sources(vec![target], &before, &after, &configured)
                        .expect_err("the malformed root must refuse");

                assert_eq!(error.class(), FailureClass::Discovery);
                assert!(error.source().is_some());
                assert!(error.to_string().contains("root src/lib.rs did not parse"));
                let projection = error
                    .into_source_projection()
                    .expect("the malformed root must retain its acquisition");
                let acquisition = projection
                    .acquisitions()
                    .as_single()
                    .expect("a root parse refusal has one acquisition");
                assert_eq!(acquisition.path(), &path("src/lib.rs"));
                assert_eq!(acquisition.text(), Some("fn {"));
                assert!(matches!(projection.cause(), Error::ModuleGraph { .. }));
            }

            #[test]
            fn retains_the_exact_acquired_external_module_rejected_by_parsing() {
                let target = source("alpha", TargetKind::Library, "src/lib.rs");
                let configuration =
                    Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
                let before = |_path: &RepositoryPath| None;
                let files = BTreeMap::from([
                    ("src/lib.rs".to_owned(), "mod child;".to_owned()),
                    ("src/child.rs".to_owned(), "fn {".to_owned()),
                ]);
                let after = |source_path: &RepositoryPath| {
                    Some(AcquiredSource::unobserved(
                        source_path.clone(),
                        files.get(&source_path.to_string()).cloned(),
                    ))
                };
                let configured = |_package: &PackageName| Some(&configuration);

                let error =
                    ModuleIndex::from_acquired_sources(vec![target], &before, &after, &configured)
                        .expect_err("the malformed external module must refuse");
                let projection = error
                    .into_source_projection()
                    .expect("the malformed external module must retain its acquisition");
                let acquisition = projection
                    .acquisitions()
                    .as_single()
                    .expect("an external parse refusal has one acquisition");

                assert_eq!(acquisition.path(), &path("src/child.rs"));
                assert_eq!(acquisition.text(), Some("fn {"));
                assert!(matches!(
                    acquisition.calls(),
                    AcquiredSourceCalls::Unobserved
                ));
                assert!(matches!(projection.cause(), Error::ModuleGraph { .. }));
            }

            #[test]
            fn retains_an_explicit_module_source_boundary_refusal_as_an_ordinary_error() {
                let root = path("src/lib.rs");
                let target = source("alpha", TargetKind::Library, "src/lib.rs");
                let configuration =
                    Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
                let before = |_path: &RepositoryPath| None;
                let after = |candidate: &RepositoryPath| {
                    (candidate == &root).then(|| {
                        AcquiredSource::unobserved(
                            candidate.clone(),
                            Some("#[path = \"missing.rs\"] mod shared;".to_owned()),
                        )
                    })
                };
                let configured = |_package: &PackageName| Some(&configuration);

                let error =
                    ModuleIndex::from_acquired_sources(vec![target], &before, &after, &configured)
                        .expect_err("a refused explicit source read must refuse the graph");

                assert_eq!(
                    error,
                    Error::ModuleGraph {
                        target: "alpha:lib:alpha".to_owned(),
                        detail: "module shared does not resolve to src/missing.rs".to_owned(),
                    }
                );
                assert!(error.source().is_none());
            }

            #[test]
            fn retains_a_conventional_candidate_boundary_refusal_as_an_ordinary_error() {
                let root = path("src/lib.rs");
                let target = source("alpha", TargetKind::Library, "src/lib.rs");
                let configuration =
                    Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
                let before = |_path: &RepositoryPath| None;
                let after = |candidate: &RepositoryPath| match candidate.to_string().as_str() {
                    "src/lib.rs" => Some(AcquiredSource::unobserved(
                        root.clone(),
                        Some("mod child;".to_owned()),
                    )),
                    "src/child.rs" => None,
                    _ => Some(AcquiredSource::unobserved(candidate.clone(), None)),
                };
                let configured = |_package: &PackageName| Some(&configuration);

                let error =
                    ModuleIndex::from_acquired_sources(vec![target], &before, &after, &configured)
                        .expect_err("an unobserved candidate must refuse uniqueness");

                assert!(matches!(error, Error::ModuleGraph { .. }));
                assert!(error.to_string().contains("resolves to neither"));
            }

            #[test]
            fn propagates_an_overlong_attributed_module_directory() {
                let override_path = format!("{}/f.rs", long_path(4087));
                let module_path = format!("src/{override_path}");
                let root = format!("#[path = \"{override_path}\"] mod longleaf;");
                let files = [
                    ("src/lib.rs", root.as_str()),
                    ("src/main.rs", "fn main() {}"),
                    (module_path.as_str(), "pub fn value() {}"),
                ];

                let error = graph(&files)
                    .expect_err("an overlong attributed child directory must refuse the graph");

                assert!(error.to_string().contains("module path"));
            }

            #[test]
            fn refuses_a_missing_explicit_module_source() {
                let error = graph(&[
                    ("src/lib.rs", "#[path = \"missing.rs\"] mod shared;"),
                    ("src/main.rs", "fn main() {}"),
                ])
                .expect_err("a missing explicit module source must refuse");

                assert!(error.to_string().contains("does not resolve to"));
            }

            #[test]
            fn refuses_each_overlong_conventional_module_projection() {
                let cases = [
                    (TargetKind::Binary, format!("{}/a.rs", long_path(4091))),
                    (TargetKind::Library, format!("{}/lib.rs", long_path(4089))),
                    (TargetKind::Library, format!("{}/lib.rs", long_path(4086))),
                ];

                for (kind, root) in cases {
                    let files = [(root.as_str(), "mod leaf;")];
                    let error = resolved(vec![source("alpha", kind, &root)], &files)
                        .expect_err("an overlong conventional path must refuse");

                    assert!(error.to_string().contains("module path"));
                }
            }

            #[test]
            fn refuses_an_overlong_inline_module_directory() {
                let root = format!("{}/a.rs", long_path(4091));
                let files = [(root.as_str(), "mod leaf {}")];

                let error = resolved(vec![source("alpha", TargetKind::Binary, &root)], &files)
                    .expect_err("an overlong inline module directory must refuse");

                assert!(error.to_string().contains("module path"));
            }

            #[test]
            fn retains_an_overdeep_logical_module_its_descendant_and_supported_sibling() {
                let depth = MAX_PATH_COMPONENTS + 1;
                let root_text = format!(
                    "mod ordinary; {}mod leaf;{}",
                    "mod nested {".repeat(depth),
                    "}".repeat(depth)
                );
                let leaf_path = format!("src/{}leaf.rs", "nested/".repeat(depth));
                let child_path = format!("src/{}leaf/child.rs", "nested/".repeat(depth));
                let files = [
                    ("src/lib.rs", root_text.as_str()),
                    ("src/ordinary.rs", "pub fn ordinary() {}"),
                    (leaf_path.as_str(), "mod child;"),
                    (child_path.as_str(), "pub fn value() {}"),
                ];

                let index = resolved(
                    vec![source("alpha", TargetKind::Library, "src/lib.rs")],
                    &files,
                )
                .expect("an overdeep logical identity must not stop graph traversal");
                let ordinary = index
                    .locate(&path("src/ordinary.rs"))
                    .expect("the supported sibling must locate")
                    .expect("the supported sibling must be claimed");
                let leaf = index
                    .locate(&path(&leaf_path))
                    .expect("the overdeep module must locate")
                    .expect("the overdeep module must be claimed");
                let child = index
                    .locate(&path(&child_path))
                    .expect("the overdeep descendant must locate")
                    .expect("the overdeep descendant must be claimed");

                assert_eq!(ordinary.module.to_string(), "ordinary");
                assert!(ordinary.module.supported().is_some());
                assert_eq!(
                    leaf.module
                        .unsupported()
                        .expect("the overdeep logical module must be unsupported")
                        .components()
                        .len(),
                    depth + 1
                );
                assert_eq!(
                    child
                        .module
                        .unsupported()
                        .expect("the descendant must retain unsupported ownership")
                        .components()
                        .len(),
                    depth + 2
                );
            }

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
                let projection = error
                    .into_source_projection()
                    .expect("the unresolved module must retain every acquisition");
                let paths: Vec<_> = projection
                    .acquisitions()
                    .iter()
                    .map(|acquisition| acquisition.path().to_string())
                    .collect();

                assert!(
                    projection
                        .cause()
                        .to_string()
                        .contains("resolves to neither")
                );
                assert_eq!(
                    paths,
                    ["src/lib.rs", "src/missing.rs", "src/missing/mod.rs"]
                );
            }

            #[test]
            fn retains_the_external_declarer_and_candidates_for_a_nested_refusal() {
                let error = graph(&[
                    ("src/lib.rs", "mod outer;"),
                    ("src/main.rs", "fn main() {}"),
                    ("src/outer.rs", "mod missing;"),
                ])
                .expect_err("an unresolved external descendant must refuse");
                let projection = error
                    .into_source_projection()
                    .expect("the nested refusal must retain exact acquisitions");
                let paths: Vec<_> = projection
                    .acquisitions()
                    .iter()
                    .map(|acquisition| acquisition.path().to_string())
                    .collect();

                assert_eq!(
                    paths,
                    [
                        "src/outer.rs",
                        "src/outer/missing.rs",
                        "src/outer/missing/mod.rs",
                    ]
                );
            }

            #[test]
            fn resolves_a_path_overridden_module() {
                let index = graph(&[
                    ("src/lib.rs", "#[path = \"./elsewhere.rs\"] mod shared;"),
                    ("src/main.rs", "fn main() {}"),
                    ("src/elsewhere.rs", "pub fn value() {}"),
                ])
                .expect("an explicit module path must resolve");

                let location = index
                    .locate(&path("src/elsewhere.rs"))
                    .expect("the explicit path must locate")
                    .expect("the library must own the explicit module");
                assert_eq!(location.module.to_string(), "shared");
            }

            #[test]
            fn resolves_an_active_cfg_attr_path_override() {
                let index = graph(&[
                    (
                        "src/lib.rs",
                        "#[cfg_attr(unix, path = \"elsewhere.rs\")] mod shared;",
                    ),
                    ("src/main.rs", "fn main() {}"),
                    ("src/elsewhere.rs", "pub fn value() {}"),
                ])
                .expect("an active path override must resolve");

                assert!(
                    index
                        .locate(&path("src/elsewhere.rs"))
                        .expect("the explicit path must locate")
                        .is_some()
                );
            }

            #[test]
            fn resolves_a_path_relative_to_the_declaring_source_file() {
                let index = graph(&[
                    ("src/lib.rs", "mod model;"),
                    ("src/main.rs", "fn main() {}"),
                    (
                        "src/model.rs",
                        "#[path = \"model/witness.rs\"] mod witness;",
                    ),
                    ("src/model/witness.rs", "pub fn value() {}"),
                ])
                .expect("the declaring source directory must anchor the explicit path");

                let location = index
                    .locate(&path("src/model/witness.rs"))
                    .expect("the explicit path must locate")
                    .expect("the library must own the explicit module");
                assert_eq!(location.module.to_string(), "model::witness");
            }

            #[test]
            fn normalizes_a_parent_component_inside_the_repository() {
                let index = graph(&[
                    (
                        "src/lib.rs",
                        "#[path = \"model\"] mod nested { #[path = \"../shared.rs\"] mod shared; }",
                    ),
                    ("src/main.rs", "fn main() {}"),
                    ("src/shared.rs", "pub fn value() {}"),
                ])
                .expect("an attributed path may move within the repository");

                assert!(
                    index
                        .locate(&path("src/shared.rs"))
                        .expect("the normalized path must locate")
                        .is_some()
                );
            }

            #[test]
            fn resolves_a_path_inside_an_inline_module() {
                let index = graph(&[
                    (
                        "src/lib.rs",
                        "#[path = \"thread_files\"] mod thread { mod local; }",
                    ),
                    ("src/main.rs", "fn main() {}"),
                    ("src/thread_files/local.rs", "pub fn value() {}"),
                ])
                .expect("an inline module path must anchor its descendants");

                let location = index
                    .locate(&path("src/thread_files/local.rs"))
                    .expect("the nested path must locate")
                    .expect("the library must own the nested module");
                assert_eq!(location.module.to_string(), "thread::local");
            }

            #[test]
            fn refuses_unusable_and_unknown_module_gates() {
                let unusable = graph(&[
                    ("src/lib.rs", "#[cfg(custom(unix))] mod shared;"),
                    ("src/main.rs", "fn main() {}"),
                ])
                .expect_err("an unsupported gate must refuse");
                let unusable_projection = unusable
                    .into_source_projection()
                    .expect("the gate refusal must retain its declaring source");
                assert!(
                    unusable_projection
                        .cause()
                        .to_string()
                        .contains("unusable gate")
                );
                assert_eq!(
                    unusable_projection
                        .acquisitions()
                        .as_single()
                        .expect("the gate has one declaring source")
                        .path(),
                    &path("src/lib.rs")
                );

                let unknown = graph(&[
                    ("src/lib.rs", "#[cfg(custom)] mod shared;"),
                    ("src/main.rs", "fn main() {}"),
                ])
                .expect_err("an unknown gate must refuse");
                assert!(unknown.to_string().contains("undecidable gate"));

                let cfg_attr = graph(&[
                    ("src/lib.rs", "#[cfg_attr] mod shared;"),
                    ("src/main.rs", "fn main() {}"),
                ])
                .expect_err("an unusable path gate must refuse");
                assert!(cfg_attr.to_string().contains("unusable cfg_attr"));

                let attributed = graph(&[
                    ("src/lib.rs", "#[path] mod shared;"),
                    ("src/main.rs", "fn main() {}"),
                ])
                .expect_err("an unusable path attribute must refuse through the graph");
                assert!(attributed.to_string().contains("path attribute"));
            }

            #[test]
            fn reports_a_malformed_path_override_at_its_exact_boundary() {
                let error = graph(&[
                    ("src/lib.rs", "#[cfg_attr()] mod shared;"),
                    ("src/main.rs", "fn main() {}"),
                ])
                .expect_err("an empty path override must refuse");

                assert!(
                    error.to_string().contains("empty cfg_attr"),
                    "path override refusal must be specific: {error}"
                );
            }

            #[test]
            fn reports_every_other_path_override_refusal_through_the_graph() {
                let cases = [
                    (
                        "#[path = \"one.rs\"] #[path = \"two.rs\"] mod shared;",
                        "several active path overrides",
                    ),
                    ("#[cfg_attr] mod shared;", "unusable cfg_attr"),
                    (
                        "#[cfg_attr(custom(unix), path = \"elsewhere.rs\")] mod shared;",
                        "unusable cfg_attr",
                    ),
                    (
                        "#[cfg_attr(custom, path = \"elsewhere.rs\")] mod shared;",
                        "undecidable cfg_attr",
                    ),
                    (
                        "#[path = \"one.rs\"] #[cfg_attr(unix, allow(dead_code), path = \"two.rs\")] mod shared;",
                        "several active path overrides",
                    ),
                    ("#[path] mod shared;", "path attribute"),
                    (
                        "#[path = concat!(\"elsewhere\", \".rs\")] mod shared;",
                        "path attribute",
                    ),
                    ("#[path = 1] mod shared;", "path attribute"),
                    ("#[cfg_attr(unix, path = 1)] mod shared;", "path attribute"),
                ];

                for (declaration, detail) in cases {
                    let error =
                        graph(&[("src/lib.rs", declaration), ("src/main.rs", "fn main() {}")])
                            .expect_err("an unusable path override must refuse");

                    assert!(
                        error.to_string().contains(detail),
                        "the refusal lost {detail:?}: {error}"
                    );
                }
            }

            #[test]
            fn follows_inline_modules_and_refuses_ambiguous_or_malformed_sources() {
                let inline = graph(&[
                    ("src/lib.rs", "mod domain { pub fn value() {} }"),
                    ("src/main.rs", "fn main() {}"),
                ])
                .expect("an inline module needs no external source");
                assert!(
                    inline
                        .locate(&path("src/lib.rs"))
                        .expect("the root must locate")
                        .is_some()
                );

                let ambiguous = graph(&[
                    ("src/lib.rs", "mod shared;"),
                    ("src/main.rs", "fn main() {}"),
                    ("src/shared.rs", "pub fn flat() {}"),
                    ("src/shared/mod.rs", "pub fn rooted() {}"),
                ])
                .expect_err("two conventional sources must refuse");
                let ambiguous_projection = ambiguous
                    .into_source_projection()
                    .expect("ambiguity must retain the declarer and both candidates");
                let ambiguous_paths: Vec<_> = ambiguous_projection
                    .acquisitions()
                    .iter()
                    .map(|acquisition| acquisition.path().to_string())
                    .collect();
                assert!(
                    ambiguous_projection
                        .cause()
                        .to_string()
                        .contains("resolves to both")
                );
                assert_eq!(
                    ambiguous_paths,
                    ["src/lib.rs", "src/shared.rs", "src/shared/mod.rs"]
                );

                let malformed = graph(&[
                    ("src/lib.rs", "mod shared;"),
                    ("src/main.rs", "fn main() {}"),
                    ("src/shared.rs", "fn {"),
                ])
                .expect_err("a malformed module source must refuse");
                assert!(malformed.to_string().contains("did not parse"));

                let nested_failure = graph(&[
                    ("src/lib.rs", "mod outer { mod missing; }"),
                    ("src/main.rs", "fn main() {}"),
                ])
                .expect_err("an unresolved inline descendant must refuse");
                assert!(nested_failure.to_string().contains("resolves to neither"));

                let raw = graph(&[
                    ("src/lib.rs", "mod r#type { pub fn value() {} }"),
                    ("src/main.rs", "fn main() {}"),
                ])
                .expect("a valid raw inline module must remain traversable");
                let unicode = graph(&[
                    ("src/lib.rs", "mod caf\u{e9} { pub fn value() {} }"),
                    ("src/main.rs", "fn main() {}"),
                ])
                .expect("a valid Unicode inline module must remain traversable");
                assert!(matches!(raw.locate(&path("src/lib.rs")), Ok(Some(_))));
                assert!(matches!(unicode.locate(&path("src/lib.rs")), Ok(Some(_))));
            }

            #[test]
            fn retains_unsupported_logical_ownership_while_following_physical_modules() {
                let index = graph(&[
                (
                    "src/lib.rs",
                    "mod r#type; mod caf\u{e9}; mod outer { mod r#match; mod \u{6771}\u{4eac}; } \
                     #[path = \"literal-r#async.rs\"] mod r#async; \
                     #[path = \"literal-unicode.rs\"] mod \u{e9}l\u{e8}ve;",
                ),
                ("src/main.rs", "fn main() {}"),
                ("src/type.rs", "mod child;"),
                ("src/type/child.rs", "pub fn value() {}"),
                ("src/caf\u{e9}.rs", "pub fn value() {}"),
                ("src/outer/match.rs", "pub fn value() {}"),
                ("src/outer/\u{6771}\u{4eac}.rs", "pub fn value() {}"),
                ("src/literal-r#async.rs", "pub fn value() {}"),
                ("src/literal-unicode.rs", "pub fn value() {}"),
            ])
            .expect("valid unsupported logical identities must not refuse the graph");

                for (physical, logical) in [
                    ("src/type.rs", "r#type"),
                    ("src/type/child.rs", "r#type::child"),
                    ("src/caf\u{e9}.rs", "caf\u{e9}"),
                    ("src/outer/match.rs", "outer::r#match"),
                    ("src/outer/\u{6771}\u{4eac}.rs", "outer::\u{6771}\u{4eac}"),
                    ("src/literal-r#async.rs", "r#async"),
                    ("src/literal-unicode.rs", "\u{e9}l\u{e8}ve"),
                ] {
                    let location = index
                        .locate(&path(physical))
                        .expect("the physical source must locate")
                        .expect("the module must claim its physical source");
                    let unsupported = location
                        .module
                        .unsupported()
                        .expect("the logical identity must remain explicitly unsupported");

                    assert_eq!(unsupported.to_string(), logical);
                    assert!(location.module.supported().is_none());
                }
            }

            #[test]
            fn conventional_ambiguity_uses_supported_and_unraw_physical_names() {
                let cases = [
                    ("mod shared;", "src/shared.rs", "src/shared/mod.rs"),
                    ("mod r#type;", "src/type.rs", "src/type/mod.rs"),
                    ("mod caf\u{e9};", "src/caf\u{e9}.rs", "src/caf\u{e9}/mod.rs"),
                ];

                for (declaration, flat, rooted) in cases {
                    let error = graph(&[
                        ("src/lib.rs", declaration),
                        ("src/main.rs", "fn main() {}"),
                        (flat, "pub fn flat() {}"),
                        (rooted, "pub fn rooted() {}"),
                    ])
                    .expect_err("both physical conventions must remain ambiguous");
                    let projection = error
                        .into_source_projection()
                        .expect("the ambiguity must retain its exact acquisitions");
                    let physical: Vec<_> = projection
                        .acquisitions()
                        .iter()
                        .skip(1)
                        .map(|acquisition| acquisition.path().to_string())
                        .collect();

                    assert_eq!(physical, [flat, rooted]);
                    assert!(projection.cause().to_string().contains("resolves to both"));
                }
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

            #[test]
            fn refuses_an_attributed_path_outside_the_supported_repository_surface() {
                for declaration in [
                    "#[path = \"/outside.rs\"] mod shared;",
                    r#"#[path = "else\\where.rs"] mod shared;"#,
                    "#[path = \"../../outside.rs\"] mod shared;",
                    "#[path = \"../\"] mod shared;",
                ] {
                    let error =
                        graph(&[("src/lib.rs", declaration), ("src/main.rs", "fn main() {}")])
                            .expect_err("a path outside the repository source model must refuse");
                    assert!(error.to_string().contains("module path"));
                }
            }

            #[test]
            fn resolves_an_attributed_module_source_at_the_repository_root() {
                let index = graph(&[
                    ("src/lib.rs", "#[path = \"../shared.rs\"] mod shared;"),
                    ("src/main.rs", "fn main() {}"),
                    ("shared.rs", "pub fn value() {}"),
                ])
                .expect("a repository-root module source must resolve");

                assert!(
                    index
                        .locate(&path("shared.rs"))
                        .expect("the shared path must locate")
                        .is_some()
                );
            }
        }
    }

    mod joined {
        use super::super::{ModuleBase, joined};
        use super::path;

        #[test]
        fn refuses_an_invalid_component() {
            let error = joined(&ModuleBase::Directory(path("src")), "..")
                .expect_err("a traversal must refuse");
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
            assert_eq!(error.clone().into_source_projection(), Err(error));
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

#[cfg(test)]
/// Workspace-context properties, grouped by public contract.
#[expect(
    clippy::expect_used,
    reason = "property fixtures use fixed values that must remain valid"
)]
#[expect(
    clippy::inline_modules,
    reason = "property tests live inline with the code under test"
)]
#[expect(
    clippy::single_call_fn,
    reason = "named property fixtures keep generation separate from the act under test"
)]
mod proptests {
    use super::{Error, ModuleIndex, SourceTarget};
    use crate::model::function::{
        CargoTarget, MAX_IDENTIFIER_BYTES, MAX_PATH_COMPONENTS, PackageName, TargetKind, TargetName,
    };
    use crate::model::repository::RepositoryPath;
    use crate::source::config::Configuration;
    use proptest::collection::btree_set;
    use proptest::prelude::*;
    use std::collections::{BTreeMap, BTreeSet};

    const MAX_IDENTITY_EXCESS: usize = 8;

    /// One valid source target derived independently from the contract under
    /// test.
    fn source(value: u8) -> SourceTarget {
        SourceTarget {
            target: CargoTarget {
                package: PackageName::parse("alpha").expect("the package must parse"),
                name: TargetName::parse(&format!("tool{value}"))
                    .expect("the target name must parse"),
                kind: TargetKind::Binary,
            },
            root: RepositoryPath::parse(&format!("src/bin/tool{value}.rs"))
                .expect("the source path must parse"),
        }
    }

    /// A non-empty target order and its canonical ascending projection.
    fn target_orders() -> impl Strategy<Value = (Vec<u8>, Vec<String>)> {
        (btree_set(u8::MIN..=31, 1..=8), any::<bool>()).prop_map(
            |(values, reversed): (BTreeSet<u8>, bool)| {
                let mut input: Vec<u8> = values.iter().copied().collect();
                if reversed {
                    input.reverse();
                }
                let expected: Vec<String> = values
                    .into_iter()
                    .map(|value| format!("tool{value}"))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                (input, expected)
            },
        )
    }

    /// One active configuration for generated module graphs.
    fn configuration() -> Configuration {
        Configuration::new(&["unix"], &[], &[]).expect("the configuration must build")
    }

    /// One valid relative path text with exactly the requested byte length.
    fn long_path_text(length: usize) -> String {
        let full = length.div_euclid(256);
        let remainder = length.rem_euclid(256);
        let mut segments = vec!["a".repeat(255); full];
        if remainder > 0 {
            segments.push("a".repeat(remainder));
        }
        segments.join("/")
    }

    /// Resolves one generated public source graph.
    fn source_graph(
        target: SourceTarget,
        declaration: String,
        mut files: BTreeMap<RepositoryPath, String>,
    ) -> Result<ModuleIndex, Error> {
        files.insert(target.root.clone(), declaration);
        let configuration = configuration();
        let before = |_path: &RepositoryPath| None;
        let after = |path: &RepositoryPath| files.get(path).cloned();
        let configured = |_package: &PackageName| Some(&configuration);

        ModuleIndex::from_sources(vec![target], &before, &after, &configured)
    }

    /// Resolves one generated binary module graph with caller-owned files.
    fn graph_with_files(
        value: u8,
        declaration: String,
        files: BTreeMap<RepositoryPath, String>,
    ) -> Result<ModuleIndex, Error> {
        source_graph(source(value), declaration, files)
    }

    /// Resolves one generated binary module carrying exact source text.
    fn module_graph_with_text(
        value: u8,
        declaration: String,
        module_path: RepositoryPath,
        module_text: &str,
    ) -> Result<ModuleIndex, Error> {
        let files = BTreeMap::from([(module_path, module_text.to_owned())]);
        graph_with_files(value, declaration, files)
    }

    /// Resolves one generated public module-graph contract.
    fn module_graph(
        value: u8,
        declaration: String,
        module_path: RepositoryPath,
    ) -> Result<ModuleIndex, Error> {
        module_graph_with_text(value, declaration, module_path, "pub fn value() {}")
    }

    /// Whether one generated graph refusal is the expected module-graph cause,
    /// with or without successful acquisition evidence.
    fn module_graph_refusal(result: &Result<ModuleIndex, Error>) -> bool {
        match result {
            Err(Error::ModuleGraph { .. }) => true,
            Err(Error::SourceProjection { source }) => {
                matches!(source.cause(), Error::ModuleGraph { .. })
            }
            Ok(_) | Err(Error::DuplicateTarget { .. } | Error::AmbiguousPath { .. }) => false,
        }
    }

    mod module_index {
        mod from_sources {
            use super::super::*;

            proptest! {
            #[test]
            fn current_only_and_absent_historical_graphs_are_identical(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let path = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/{module}.rs"),
                )
                .expect("the module path must parse");
                let declaration = format!("mod {module};");
                let files = BTreeMap::from([
                    (target.root.clone(), declaration.clone()),
                    (path, "pub fn value() {}".to_owned()),
                ]);
                let configuration = configuration();
                let read = |source_path: &RepositoryPath| files.get(source_path).cloned();
                let configured = |_package: &PackageName| Some(&configuration);

                let current = ModuleIndex::from_current_sources(
                    vec![target.clone()],
                    &read,
                    &configured,
                );
                let two_sided = source_graph(target, declaration, files);

                prop_assert_eq!(current, two_sided);
            }

            #[test]
            fn resolves_every_generated_file_module(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/{module}.rs"),
                )
                .expect("the module path must parse");
                let declaration = format!("mod {module};");

                let observed = module_graph(value, declaration, path.clone())
                    .and_then(|index| index.locate(&path))
                    .map(|location| location.map(|found| found.module.to_string()));

                prop_assert_eq!(observed, Ok(Some(module)));
            }

            #[test]
            fn resolves_every_generated_directory_module(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/{module}/mod.rs"),
                )
                .expect("the module path must parse");
                let declaration = format!("mod {module};");

                let observed = module_graph(value, declaration, path.clone())
                    .and_then(|index| index.locate(&path))
                    .map(|location| location.map(|found| found.module.to_string()));

                prop_assert_eq!(observed, Ok(Some(module)));
            }

            #[test]
            fn resolves_every_generated_attributed_non_rust_module(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.txt"))
                    .expect("the module path must parse");
                let declaration = format!("#[path = \"{module}.txt\"] mod {module};");

                let observed = module_graph(value, declaration, path.clone())
                    .and_then(|index| index.locate(&path))
                    .map(|location| location.map(|found| found.module.to_string()));

                prop_assert_eq!(observed, Ok(Some(module)));
            }

            #[test]
            fn refuses_generated_missing_explicit_module_sources(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse("src/bin/present.rs")
                    .expect("the unrelated path must parse");
                let declaration = format!(
                    "#[path = \"missing.rs\"] mod {module};"
                );
                let expected_declaration = declaration.clone();
                let expected_path = RepositoryPath::parse("src/bin/missing.rs")
                    .expect("the missing path must parse");

                let result = module_graph(value, declaration, path);
                let projection = result
                    .expect_err("a missing explicit module source must refuse")
                    .into_source_projection()
                    .expect("the missing module must retain its acquisition");
                let observed: Vec<_> = projection
                    .acquisitions()
                    .iter()
                    .map(|acquisition| (acquisition.path().clone(), acquisition.text()))
                    .collect();

                prop_assert_eq!(
                    observed,
                    vec![
                        (
                            RepositoryPath::parse(&format!("src/bin/tool{value}.rs"))
                                .expect("the declaring path must parse"),
                            Some(expected_declaration.as_str()),
                        ),
                        (expected_path, None),
                    ]
                );
                prop_assert!(matches!(projection.cause(), Error::ModuleGraph { .. }),
                    "a missing explicit module source must retain its graph refusal");
            }

            #[test]
            fn refuses_generated_malformed_root_sources(
                value in u8::MIN..=31,
                suffix in "[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let expected_path = target.root.clone();
                let malformed = format!("fn {suffix} {{");
                let expected_text = malformed.clone();

                let result = source_graph(target, malformed, BTreeMap::new());
                let projection = result
                    .expect_err("a malformed root source must refuse")
                    .into_source_projection()
                    .expect("the malformed root must retain its acquisition");
                let acquisition = projection
                    .acquisitions()
                    .as_single()
                    .expect("a root parse refusal has one acquisition");

                prop_assert_eq!(acquisition.path(), &expected_path);
                prop_assert_eq!(
                    acquisition.text(),
                    Some(expected_text.as_str())
                );
                prop_assert!(matches!(projection.cause(), Error::ModuleGraph { .. }),
                    "a malformed root source must retain its graph refusal");
            }

            #[test]
            fn resolves_generated_repository_root_sources(
                value in u8::MIN..=31,
                suffix in "[a-z0-9_]{0,15}",
            ) {
                let template = source(value);
                let target = SourceTarget {
                    target: template.target,
                    root: RepositoryPath::parse("lib.rs")
                        .expect("the repository-root source must parse"),
                };
                let source = format!("pub fn value_{suffix}() {{}}");

                let root = target.root.clone();
                let index = source_graph(target, source, BTreeMap::new())
                    .expect("a repository-root source must resolve");
                let located = index
                    .locate(&root)
                    .expect("the repository-root path must locate")
                    .expect("the target must claim its repository-root source");

                prop_assert!(located.module.is_root());
            }

            #[test]
            fn refuses_generated_non_rust_root_sources(
                value in u8::MIN..=31,
                suffix in "[a-z0-9_]{0,15}",
            ) {
                let template = source(value);
                let target = SourceTarget {
                    target: template.target,
                    root: RepositoryPath::parse("src/lib.txt")
                        .expect("the non-Rust root must parse"),
                };
                let source = format!("pub fn value_{suffix}() {{}}");

                let result = source_graph(target, source, BTreeMap::new());

                prop_assert!(module_graph_refusal(&result),
                    "a non-Rust root source must refuse");
            }

            #[test]
            fn refuses_generated_missing_package_configurations(
                value in u8::MIN..=31,
                suffix in "[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let source = format!("pub fn value_{suffix}() {{}}");
                let before = |_path: &RepositoryPath| None;
                let after = |_path: &RepositoryPath| Some(source.clone());
                let configured = |_package: &PackageName| None;

                let result = ModuleIndex::from_sources(
                    vec![target],
                    &before,
                    &after,
                    &configured,
                );

                prop_assert!(module_graph_refusal(&result),
                    "a missing package configuration must refuse");
            }

            #[test]
            fn refuses_generated_duplicate_source_targets(
                value in u8::MIN..=31,
                suffix in "[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let source = format!("pub fn value_{suffix}() {{}}");
                let configuration = configuration();
                let read = |_path: &RepositoryPath| Some(source.clone());
                let configured = |_package: &PackageName| Some(&configuration);

                let result = ModuleIndex::from_sources(
                    vec![target.clone(), target],
                    &read,
                    &read,
                    &configured,
                );

                prop_assert!(matches!(result, Err(Error::DuplicateTarget { .. })),
                    "a duplicate source target must refuse");
            }

            #[test]
            fn refuses_generated_malformed_historical_roots(
                value in u8::MIN..=31,
                suffix in "[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let expected_path = target.root.clone();
                let current = format!("pub fn value_{suffix}() {{}}");
                let configuration = configuration();
                let before = |_path: &RepositoryPath| Some("fn {".to_owned());
                let after = |_path: &RepositoryPath| Some(current.clone());
                let configured = |_package: &PackageName| Some(&configuration);

                let result = ModuleIndex::from_sources(
                    vec![target],
                    &before,
                    &after,
                    &configured,
                );
                let projection = result
                    .expect_err("a malformed historical root must refuse")
                    .into_source_projection()
                    .expect("the historical root must retain its acquisition");
                let acquisition = projection
                    .acquisitions()
                    .as_single()
                    .expect("a historical root parse refusal has one acquisition");

                prop_assert_eq!(acquisition.path(), &expected_path);
                prop_assert_eq!(acquisition.text(), Some("fn {"));
                prop_assert!(matches!(projection.cause(), Error::ModuleGraph { .. }),
                    "a malformed historical root must retain its graph refusal");
            }

            #[test]
            fn resolves_generated_historical_and_current_roots(
                value in u8::MIN..=31,
                suffix in "[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let historical = format!("pub fn before_{suffix}() {{}}");
                let current = format!("pub fn after_{suffix}() {{}}");
                let configuration = configuration();
                let before = |_path: &RepositoryPath| Some(historical.clone());
                let after = |_path: &RepositoryPath| Some(current.clone());
                let configured = |_package: &PackageName| Some(&configuration);

                let result = ModuleIndex::from_sources(
                    vec![target],
                    &before,
                    &after,
                    &configured,
                );

                prop_assert!(result.is_ok(),
                    "valid historical and current roots must resolve");
            }

            #[test]
            fn refuses_generated_missing_current_roots(
                value in u8::MIN..=31,
                suffix in "[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let expected_path = target.root.clone();
                let historical = format!("pub fn before_{suffix}() {{}}");
                let configuration = configuration();
                let before = |_path: &RepositoryPath| Some(historical.clone());
                let after = |_path: &RepositoryPath| None;
                let configured = |_package: &PackageName| Some(&configuration);

                let result = ModuleIndex::from_sources(
                    vec![target],
                    &before,
                    &after,
                    &configured,
                );
                let projection = result
                    .expect_err("a missing current root must refuse")
                    .into_source_projection()
                    .expect("the missing current root must retain its acquisition");
                let acquisition = projection
                    .acquisitions()
                    .as_single()
                    .expect("a missing current root has one acquisition");

                prop_assert_eq!(acquisition.path(), &expected_path);
                prop_assert_eq!(acquisition.text(), None);
                prop_assert!(matches!(projection.cause(), Error::ModuleGraph { .. }),
                    "a missing current root must retain its graph refusal");
            }

            #[test]
            fn refuses_generated_unusable_module_gates(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let declaration = format!("#[cfg(custom(unix))] mod {module};");

                let result = source_graph(target, declaration, BTreeMap::new());

                prop_assert!(module_graph_refusal(&result),
                    "an unusable module gate must refuse");
            }

            #[test]
            fn ignores_generated_inactive_modules(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let declaration = format!("#[cfg(windows)] mod {module};");

                let result = source_graph(target, declaration, BTreeMap::new());

                prop_assert!(result.is_ok(), "an inactive module needs no source");
            }

            #[test]
            fn refuses_generated_unknown_module_gates(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let declaration = format!("#[cfg(custom)] mod {module};");

                let result = source_graph(target, declaration, BTreeMap::new());

                prop_assert!(module_graph_refusal(&result),
                    "an unknown module gate must refuse");
            }

            #[test]
            fn follows_generated_descendants_of_raw_modules(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/type/{module}.rs"),
                )
                .expect("the raw module's physical descendant path must parse");
                let declaration = format!("mod r#type {{ mod {module}; }}");

                let location = module_graph(value, declaration, path.clone())
                    .and_then(|index| index.locate(&path))
                    .expect("a raw module descendant must locate")
                    .expect("the raw module must claim its descendant");

                prop_assert_eq!(location.module.to_string(), format!("r#type::{module}"));
                prop_assert!(location.module.supported().is_none());
                prop_assert_eq!(
                    location
                        .module
                        .unsupported()
                        .expect("the raw logical path must be unsupported")
                        .components(),
                    &["r#type".to_owned(), module],
                );
            }

            #[test]
            fn follows_generated_descendants_of_unicode_modules(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/caf\u{e9}/{module}.rs"),
                )
                .expect("the Unicode module's physical descendant path must parse");
                let declaration = format!("mod caf\u{e9} {{ mod {module}; }}");

                let location = module_graph(value, declaration, path.clone())
                    .and_then(|index| index.locate(&path))
                    .expect("a Unicode module descendant must locate")
                    .expect("the Unicode module must claim its descendant");

                prop_assert_eq!(
                    location.module.to_string(),
                    format!("caf\u{e9}::{module}")
                );
                prop_assert!(location.module.supported().is_none());
            }

            #[test]
            fn follows_generated_descendants_of_overlong_modules(
                value in u8::MIN..=31,
                excess in 1..=MAX_IDENTITY_EXCESS,
                child in "child_[a-z0-9_]{0,15}",
            ) {
                let length = MAX_IDENTIFIER_BYTES
                    .checked_add(excess)
                    .expect("the generated identifier length must fit");
                let module = "m".repeat(length);
                let directory = format!("overlong_{value}");
                let path = RepositoryPath::parse(
                    &format!("src/bin/{directory}/{child}.rs"),
                )
                .expect("the attributed descendant path must parse");
                let declaration = format!(
                    "#[path = \"{directory}\"] mod {module} {{ mod {child}; }}"
                );

                let location = module_graph(value, declaration, path.clone())
                    .and_then(|index| index.locate(&path))
                    .expect("an overlong module descendant must locate")
                    .expect("the overlong module must claim its descendant");
                let unsupported = location
                    .module
                    .unsupported()
                    .expect("the overlong logical path must be unsupported");

                prop_assert_eq!(
                    unsupported.components(),
                    &[module, child],
                );
                prop_assert!(location.module.supported().is_none());
            }

            #[test]
            fn refuses_generated_overlong_inline_module_directories(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let template = source(value);
                let root = RepositoryPath::parse(
                    &format!("{}/a.rs", long_path_text(4091)),
                )
                .expect("the maximum-length binary root must parse");
                let target = SourceTarget {
                    target: template.target,
                    root,
                };
                let declaration = format!("mod {module} {{}}");

                let result = source_graph(target, declaration, BTreeMap::new());

                prop_assert!(module_graph_refusal(&result),
                    "an overlong inline module directory must refuse");
            }

            #[test]
            fn refuses_generated_invalid_inline_path_overrides(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let target = source(value);
                let declaration = format!(
                    "#[path = \"/outside\"] mod {module} {{}}"
                );

                let result = source_graph(target, declaration, BTreeMap::new());

                prop_assert!(module_graph_refusal(&result),
                    "an invalid inline path override must refuse");
            }

            #[test]
            fn normalizes_generated_current_directory_path_components(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!(
                    "#[path = \"./{module}.rs\"] mod {module};"
                );

                let observed = module_graph(value, declaration, path.clone())
                    .and_then(|index| index.locate(&path))
                    .map(|location| location.map(|found| found.module.to_string()));

                prop_assert_eq!(observed, Ok(Some(module)));
            }

            #[test]
            fn refuses_generated_absolute_path_overrides(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse("src/bin/present.rs")
                    .expect("the unrelated path must parse");
                let declaration = format!(
                    "#[path = \"/{module}.rs\"] mod {module};"
                );

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "an absolute path override must refuse");
            }

            #[test]
            fn refuses_generated_backslash_path_overrides(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse("src/bin/present.rs")
                    .expect("the unrelated path must parse");
                let declaration = format!(
                    "#[path = \"folder\\\\{module}.rs\"] mod {module};"
                );

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "a backslash path override must refuse");
            }

            #[test]
            fn refuses_generated_escaping_path_overrides(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse("src/bin/present.rs")
                    .expect("the unrelated path must parse");
                let declaration = format!(
                    "#[path = \"../../../{module}.rs\"] mod {module};"
                );

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "an escaping path override must refuse");
            }

            #[test]
            fn refuses_generated_overlong_path_components(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse("src/bin/present.rs")
                    .expect("the unrelated path must parse");
                let component = "a".repeat(256);
                let declaration = format!(
                    "#[path = \"{component}\"] mod {module};"
                );

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "an overlong path component must refuse");
            }

            #[test]
            fn refuses_generated_missing_conventional_module_sources(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let declaration = format!("mod {module};");

                let result = graph_with_files(value, declaration, BTreeMap::new());

                prop_assert!(module_graph_refusal(&result),
                    "a missing conventional module source must refuse");
            }

            #[test]
            fn refuses_generated_ambiguous_conventional_module_sources(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let flat = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/{module}.rs"),
                )
                .expect("the flat module path must parse");
                let rooted = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/{module}/mod.rs"),
                )
                .expect("the rooted module path must parse");
                let files = BTreeMap::from([
                    (flat, "pub fn flat() {}".to_owned()),
                    (rooted, "pub fn rooted() {}".to_owned()),
                ]);
                let declaration = format!("mod {module};");

                let result = graph_with_files(value, declaration, files);

                prop_assert!(module_graph_refusal(&result),
                    "ambiguous conventional module sources must refuse");
            }

            #[test]
            fn refuses_generated_ambiguous_raw_module_sources_at_unraw_paths(
                value in u8::MIN..=31,
                flat_first in any::<bool>(),
            ) {
                let flat = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/type.rs"),
                )
                .expect("the unraw flat path must parse");
                let rooted = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/type/mod.rs"),
                )
                .expect("the unraw rooted path must parse");
                let entries = if flat_first {
                    [
                        (flat, "pub fn flat() {}".to_owned()),
                        (rooted, "pub fn rooted() {}".to_owned()),
                    ]
                } else {
                    [
                        (rooted, "pub fn rooted() {}".to_owned()),
                        (flat, "pub fn flat() {}".to_owned()),
                    ]
                };
                let files = BTreeMap::from(entries);

                let result = graph_with_files(value, "mod r#type;".to_owned(), files);

                prop_assert!(module_graph_refusal(&result),
                    "raw physical ambiguity must refuse independently of insertion order");
                let detail = result
                    .expect_err("raw physical ambiguity must refuse")
                    .to_string();
                prop_assert!(detail.contains("type.rs"));
                prop_assert!(!detail.contains("r#type.rs"));
            }

            #[test]
            fn refuses_generated_malformed_external_module_sources(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/{module}.rs"),
                )
                .expect("the module path must parse");
                let expected_path = path.clone();
                let declaration = format!("mod {module};");

                let result = module_graph_with_text(value, declaration, path, "fn {");
                let projection = result
                    .expect_err("a malformed external module source must refuse")
                    .into_source_projection()
                    .expect("the external module must retain its acquisition");
                let acquisition = projection
                    .acquisitions()
                    .as_single()
                    .expect("an external parse refusal has one acquisition");

                prop_assert_eq!(acquisition.path(), &expected_path);
                prop_assert_eq!(acquisition.text(), Some("fn {"));
                prop_assert!(matches!(projection.cause(), Error::ModuleGraph { .. }),
                    "a malformed external module source must retain its graph refusal");
            }

            #[test]
            fn follows_generated_descendants_of_overdeep_logical_modules(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
                child in "child_[a-z0-9_]{0,15}",
            ) {
                let depth = MAX_PATH_COMPONENTS + 1;
                let declaration = format!(
                    "{}mod {module};{}",
                    "mod nested {".repeat(depth),
                    "}".repeat(depth)
                );
                let path = RepositoryPath::parse(&format!(
                    "src/bin/tool{value}/{}{module}.rs",
                    "nested/".repeat(depth)
                ))
                .expect("the deep source path must parse");
                let descendant = RepositoryPath::parse(&format!(
                    "src/bin/tool{value}/{}{module}/{child}.rs",
                    "nested/".repeat(depth)
                ))
                .expect("the deep descendant path must parse");
                let files = BTreeMap::from([
                    (path, format!("mod {child};")),
                    (descendant.clone(), "pub fn value() {}".to_owned()),
                ]);

                let location = graph_with_files(value, declaration, files)
                    .and_then(|index| index.locate(&descendant))
                    .expect("an overdeep descendant must locate")
                    .expect("the overdeep module must claim its descendant");
                let unsupported = location
                    .module
                    .unsupported()
                    .expect("the overdeep logical path must be unsupported");

                prop_assert_eq!(unsupported.components().len(), depth + 2);
                prop_assert_eq!(unsupported.components().last(), Some(&child));
                prop_assert!(location.module.supported().is_none());
            }

            #[test]
            fn resolves_generated_repository_root_module_sources(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let template = source(value);
                let target = SourceTarget {
                    target: template.target,
                    root: RepositoryPath::parse("src/lib.rs")
                        .expect("the library root must parse"),
                };
                let shared = RepositoryPath::parse(&format!("{module}.rs"))
                    .expect("the repository-root module path must parse");
                let files = BTreeMap::from([
                    (shared.clone(), "pub fn value() {}".to_owned()),
                ]);
                let declaration = format!(
                    "#[path = \"../{module}.rs\"] mod {module};"
                );

                let index = source_graph(target, declaration, files)
                    .expect("a repository-root module source must resolve");
                let located = index
                    .locate(&shared)
                    .expect("the repository-root path must locate")
                    .expect("the repository-root module must be claimed");

                prop_assert_eq!(located.module.to_string(), module);
            }

            #[test]
            fn refuses_generated_overlong_conventional_module_projections(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let template = source(value);
                let root = RepositoryPath::parse(
                    &format!("{}/lib.rs", long_path_text(4089)),
                )
                .expect("the maximum-length library root must parse");
                let target = SourceTarget {
                    target: template.target,
                    root,
                };
                let declaration = format!("mod {module};");

                let result = source_graph(target, declaration, BTreeMap::new());

                prop_assert!(module_graph_refusal(&result),
                    "an overlong conventional module projection must refuse");
            }

            #[test]
            fn refuses_generated_overlong_flat_module_projections(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let template = source(value);
                let maximum_length: usize = 4095;
                let directory_length = maximum_length
                    .checked_sub(module.len())
                    .expect("a generated module name fits the path bound");
                let root = RepositoryPath::parse(
                    &format!("{}/lib.rs", long_path_text(directory_length)),
                )
                .expect("the library root must parse");
                let target = SourceTarget {
                    target: template.target,
                    root,
                };
                let declaration = format!("mod {module};");

                let result = source_graph(target, declaration, BTreeMap::new());

                prop_assert!(module_graph_refusal(&result),
                    "an overlong flat module projection must refuse");
            }

            #[test]
            fn refuses_generated_overlong_rooted_module_projections(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let template = source(value);
                let maximum_length: usize = 4092;
                let directory_length = maximum_length
                    .checked_sub(module.len())
                    .expect("a generated module name fits the path bound");
                let root = RepositoryPath::parse(
                    &format!("{}/lib.rs", long_path_text(directory_length)),
                )
                .expect("the library root must parse");
                let target = SourceTarget {
                    target: template.target,
                    root,
                };
                let declaration = format!("mod {module};");

                let result = source_graph(target, declaration, BTreeMap::new());

                prop_assert!(module_graph_refusal(&result),
                    "an overlong rooted module projection must refuse");
            }

            #[test]
            fn applies_generated_cfg_attr_paths_after_unrelated_attributes(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!(
                    "#[cfg_attr(unix, allow(dead_code), path = \"{module}.rs\")] mod {module};"
                );

                let observed = module_graph(value, declaration, path.clone())
                    .and_then(|index| index.locate(&path))
                    .map(|location| location.map(|found| found.module.to_string()));

                prop_assert_eq!(observed, Ok(Some(module)));
            }

            #[test]
            fn ignores_generated_unrelated_module_attributes(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/{module}.rs"),
                )
                .expect("the module path must parse");
                let declaration = format!("#[allow(dead_code)] mod {module};");

                let observed = module_graph(value, declaration, path.clone())
                    .and_then(|index| index.locate(&path))
                    .map(|location| location.map(|found| found.module.to_string()));

                prop_assert_eq!(observed, Ok(Some(module)));
            }

            #[test]
            fn ignores_generated_inactive_cfg_attr_path_overrides(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(
                    &format!("src/bin/tool{value}/{module}.rs"),
                )
                .expect("the module path must parse");
                let declaration = format!(
                    "#[cfg_attr(windows, path = \"elsewhere.rs\")] mod {module};"
                );

                let observed = module_graph(value, declaration, path.clone())
                    .and_then(|index| index.locate(&path))
                    .map(|location| location.map(|found| found.module.to_string()));

                prop_assert_eq!(observed, Ok(Some(module)));
            }

            #[test]
            fn refuses_generated_invalid_active_cfg_attr_path_values(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!("#[cfg_attr(unix, path = 1)] mod {module};");

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "an invalid active cfg_attr path value must refuse");
            }

            #[test]
            fn refuses_generated_duplicate_direct_path_overrides(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!(
                    "#[path = \"one.rs\"] #[path = \"two.rs\"] mod {module};"
                );

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "duplicate direct path overrides must refuse");
            }

            #[test]
            fn refuses_generated_unparseable_cfg_attrs(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!("#[cfg_attr] mod {module};");

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "an unparseable cfg_attr must refuse");
            }

            #[test]
            fn refuses_generated_empty_cfg_attrs(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!("#[cfg_attr()] mod {module};");

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "an empty cfg_attr must refuse");
            }

            #[test]
            fn refuses_generated_unsupported_cfg_attr_predicates(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!(
                    "#[cfg_attr(custom(unix), path = \"elsewhere.rs\")] mod {module};"
                );

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "an unsupported cfg_attr predicate must refuse");
            }

            #[test]
            fn refuses_generated_unknown_cfg_attr_predicates(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!(
                    "#[cfg_attr(custom, path = \"elsewhere.rs\")] mod {module};"
                );

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "an unknown cfg_attr predicate must refuse");
            }

            #[test]
            fn refuses_generated_duplicate_cfg_attr_path_overrides(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!(
                    "#[path = \"one.rs\"] #[cfg_attr(unix, allow(dead_code), path = \"two.rs\")] mod {module};"
                );

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "duplicate cfg_attr path overrides must refuse");
            }

            #[test]
            fn refuses_generated_non_name_value_path_attributes(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!("#[path] mod {module};");

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "a non-name-value path attribute must refuse");
            }

            #[test]
            fn refuses_generated_non_literal_path_values(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!(
                    "#[path = concat!(\"elsewhere\", \".rs\")] mod {module};"
                );

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "a non-literal path value must refuse");
            }

            #[test]
            fn refuses_generated_non_string_path_literals(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let path = RepositoryPath::parse(&format!("src/bin/{module}.rs"))
                    .expect("the module path must parse");
                let declaration = format!("#[path = 1] mod {module};");

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "a non-string path literal must refuse");
            }

            #[test]
            fn refuses_generated_overlong_attributed_module_directories(
                value in u8::MIN..=31,
                module in "module_[a-z0-9_]{0,15}",
            ) {
                let override_path = format!("{}/f.rs", long_path_text(4083));
                let path = RepositoryPath::parse(&format!("src/bin/{override_path}"))
                    .expect("the maximum-length module path must parse");
                let declaration = format!("#[path = \"{override_path}\"] mod {module};");

                let result = module_graph(value, declaration, path);

                prop_assert!(module_graph_refusal(&result),
                    "an overlong attributed child directory must refuse");
            }

            #[test]
            fn orders_every_target_canonically((input, expected) in target_orders()) {
                let targets: Vec<SourceTarget> = input.into_iter().map(source).collect();
                let configuration = Configuration::new(&["unix"], &[], &[])
                    .expect("the configuration must build");
                let before = |_path: &RepositoryPath| None;
                let after = |_path: &RepositoryPath| Some("pub fn value() {}".to_owned());
                let configured = |_package: &PackageName| Some(&configuration);

                let observed = ModuleIndex::from_sources(
                    targets,
                    &before,
                    &after,
                    &configured,
                )
                .map(|index| {
                    index
                        .targets()
                        .map(|target| target.target.name.text().to_owned())
                        .collect::<Vec<_>>()
                });

                prop_assert_eq!(observed, Ok(expected));
            }
            }
        }
    }
}
