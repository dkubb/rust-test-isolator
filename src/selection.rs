//! Resolve the production functions and named suites in a requested source change.

#![expect(
    clippy::question_mark_used,
    reason = "discovery propagates source and metadata errors to the caller"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "matching borrowed syntax trees uses Rust match ergonomics"
)]
#![expect(
    clippy::single_call_fn,
    reason = "named helpers isolate scope resolution, syntax projection and namespace formatting"
)]
#![expect(
    clippy::self_named_module_files,
    reason = "the binary uses the source-named module layout"
)]
#![expect(
    clippy::pub_use,
    reason = "preserve the public source selection interface"
)]

extern crate alloc;

mod external;
mod identity;
mod index;
mod visibility;

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
};
use core::{error::Error, fmt, num::NonZeroUsize, str::Utf8Error};
use std::{
    io,
    path::{Path, PathBuf, StripPrefixError},
};

use crate::ParseError;
use crate::foundation::FoundationError;
use crate::workspace::{PathError, SourcePath, TargetKey, WorkspaceError, regular_relative_path};
pub use crate::workspace::{Target, source_targets, source_targets_at};
use crate::{EditSpan, FunctionSpan, contains_edit};
pub use identity::{
    BadFunctionIdentity, BadPrefixPath, BadTestPath, ClientPrefixes, ExternalShorthand,
    FunctionIdentity, FunctionIdentityError, InventoryCompleteness, OwnerSuites, TestName,
    TestNameError, TestPrefix, TestPrefixError, ValidFunctionIdentity, ValidPrefixPath,
    ValidTestPath,
};
pub use index::SuiteKey;
use index::{Definition, Index};

/// Failure selecting changed production functions or attributing test modules.
#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::module_name_repetitions,
    reason = "SelectionError is the public module error type"
)]
pub enum SelectionError {
    /// Explicit `#[path = "..."]` attribute on an external test module used an absolute path.
    #[error("absolute module path on {name} is unsupported")]
    AbsoluteModulePath {
        /// Module identifier carrying the absolute path attribute.
        name: String,
    },
    /// Normalized or generic-stripped query matched multiple production functions.
    #[error("ambiguous production function {identity} in {} (matches: {matches})", path.display())]
    AmbiguousFunction {
        /// Function identity requested by the caller.
        identity: String,
        /// Comma-separated matching identities.
        matches: String,
        /// Source file searched.
        path: PathBuf,
    },
    /// Two executable definitions in the same file resolved to the same qualified identity.
    #[error("ambiguous source declaration {identity}")]
    AmbiguousSourceDeclaration {
        /// Colliding qualified identity.
        identity: String,
    },
    /// Two test modules resolved to the same suite module key.
    #[error("ambiguous test module {label}")]
    AmbiguousTestModule {
        /// Qualified suite module label.
        label: String,
    },
    /// Two public functions in the same module shared or shadowed the same test contract prefix.
    #[error("ambiguous test owner for {identity}")]
    AmbiguousTestOwner {
        /// Function identity whose test owner is ambiguous.
        identity: String,
    },
    /// Public function or sole module function was deleted or renamed with no executable postimage.
    #[error("deleted or renamed function {identity} has no executable postimage")]
    DeletedFunction {
        /// Removed function identity.
        identity: String,
    },
    /// Policy byte range was contained by zero or multiple executable functions.
    #[error("expected exactly one executable containing the policy edit in {path}")]
    ExpectedOneEditOwner {
        /// Source file containing the edit.
        path: SourcePath,
    },
    /// External test module declaration matched zero or both `<name>.rs` and `<name>/mod.rs`.
    #[error("expected one source file for external test module {}", path.display())]
    ExpectedOneExternalTestFile {
        /// Expected module stem or custom path.
        path: PathBuf,
    },
    /// Production-only query was given an external test file or a file not owned by `target`.
    #[error("expected a production source file: {}", path.display())]
    ExpectedProductionSource {
        /// Path supplied to the query.
        path: PathBuf,
    },
    /// Underlying selection error attributed to a specific owning file.
    #[error("{}", path.display())]
    FileContext {
        /// Owning source file path.
        path: PathBuf,
        /// Underlying selection error.
        #[source]
        source: Box<Self>,
    },
    /// String formatting failed while computing a function fingerprint.
    #[error(transparent)]
    Fmt(#[from] fmt::Error),
    /// Foundation nominal binding analysis failed.
    #[error(transparent)]
    Foundation(#[from] FoundationError),
    /// Function selected from the diff was absent from the current working tree.
    #[error("{identity} is missing in the current source")]
    FunctionMissingInCurrent {
        /// Selected function identity missing in working source.
        identity: String,
    },
    /// Policy edit byte span was empty, inverted, out of bounds, or on a non-production target.
    #[error("invalid production edit span {start}..{end} for {path}")]
    InvalidEditSpan {
        /// Exclusive byte offset.
        end: usize,
        /// Source file path.
        path: SourcePath,
        /// Inclusive byte offset.
        start: usize,
    },
    /// Indexed function declaration produced an invalid source-level function identity.
    #[error("invalid function identity {identity:?}")]
    InvalidFunctionIdentity {
        /// Raw identity string rejected by [`FunctionIdentity::try_new`].
        identity: String,
        /// Underlying [`FunctionIdentityError`] explaining the violation.
        #[source]
        source: FunctionIdentityError,
    },
    /// Shifting a function span past a BOM or shebang overflowed `usize`.
    #[error("invalid function span")]
    InvalidFunctionSpan,
    /// Span reported by the parser fell outside the source string or was empty.
    #[error("invalid source range for {identity}")]
    InvalidSourceRange {
        /// Qualified function identity.
        identity: String,
    },
    /// Owner module or contract produced an invalid test prefix.
    #[error("invalid test prefix for {identity}")]
    InvalidTestPrefix {
        /// Qualified function identity whose test prefix failed validation.
        identity: String,
        /// Underlying [`TestPrefixError`] explaining the violation.
        #[source]
        source: TestPrefixError,
    },
    /// Filesystem I/O failed while resolving a snapshot or reading a source file.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Filesystem I/O failed on a specific path while resolving external test files.
    #[error("{}", path.display())]
    IoAtPath {
        /// Path that failed I/O.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// Inline module item unexpectedly lacked its braced body.
    #[error("missing module body")]
    MissingModuleBody,
    /// Requested production function was not found in a file with zero discovered functions.
    #[error(
        "no production function {identity} in {} (no production functions discovered)",
        path.display()
    )]
    NoFunctionsDiscovered {
        /// Function identity requested by the caller.
        identity: String,
        /// Source file searched.
        path: PathBuf,
    },
    /// External test or source file traversed a symlink or non-regular path.
    #[error("{} is not a regular source path", path.display())]
    NonRegularSourcePath {
        /// Non-regular path rejected.
        path: PathBuf,
    },
    /// Out-of-line test module encountered during single-file indexing without external expansion.
    #[error("out-of-line {name} module requires cross-file test-owner resolution")]
    OutOfLineModule {
        /// Test module identifier (`tests`, `proptests`, etc.).
        name: String,
    },
    /// Out-of-line child test module inside a suite lacked its expanded body.
    #[error("out-of-line test module {name} requires cross-file ownership")]
    OutOfLineTestModule {
        /// Child test module identifier.
        name: String,
    },
    /// Requested test file existed but was not reached through the owning file's test modules.
    #[error(
        "{} is outside the declared test modules of {}",
        wanted.display(),
        owner.display()
    )]
    OutsideDeclaredTestModules {
        /// Owning production file path.
        owner: PathBuf,
        /// Requested external file path.
        wanted: PathBuf,
    },
    /// Parsing Rust or Verus source failed.
    #[error(transparent)]
    Parse(#[from] ParseError),
    /// Parsing an external test module file failed.
    #[error("{}", path.display())]
    ParseAtPath {
        /// External test file path.
        path: PathBuf,
        /// Underlying parse error.
        #[source]
        source: ParseError,
    },
    /// Workspace source path violated canonical UTF-8 normal-relative rules.
    #[error(transparent)]
    Path(#[from] PathError),
    /// Private function had a directly named test module instead of going through a public owner.
    #[error("private function {identity} has a directly named test module")]
    PrivateDirectTestModule {
        /// Private function identity.
        identity: String,
    },
    /// External test module declarations formed an include cycle.
    #[error("recursive module includes {}", path.display())]
    RecursiveModule {
        /// Repeated module file path.
        path: PathBuf,
    },
    /// Source file shebang reported by the parser did not match the input prefix.
    #[error("parsed shebang differs from source")]
    ShebangMismatch,
    /// Caller-supplied snapshot reader failed while loading a source file.
    #[error(transparent)]
    SourceRead(Box<dyn Error + Send + Sync>),
    /// Stripping the workspace root prefix from a target path failed.
    #[error(transparent)]
    StripPrefix(#[from] StripPrefixError),
    /// Target's resolved source path did not match the requested file.
    #[error("target does not own requested source {}", path.display())]
    TargetDoesNotOwnSource {
        /// Requested path.
        path: PathBuf,
    },
    /// Changed test module had no matching public owner while candidate public owners exist.
    #[error(
        "changed test module {label} has no public owner (public owners in module: {candidates})"
    )]
    TestModuleNoMatchingPublicOwner {
        /// Comma-separated candidate public owner contracts in the module.
        candidates: String,
        /// Changed test module label.
        label: String,
    },
    /// Changed test module belonged to a module with no public functions at all.
    #[error("changed test module {label} has no public owner (no public functions in module)")]
    TestModuleNoPublicOwner {
        /// Changed test module label.
        label: String,
    },
    /// Bare `verus!` wrapper appeared alongside an unexpanded macro without unambiguous binding.
    #[error(
        "unbound Verus wrapper `{path}` alongside an unexpanded macro; qualify as `::vstd::prelude::verus!` or `::verin::verus!`"
    )]
    UnboundVerusWrapper {
        /// Macro invocation path tokens.
        path: String,
    },
    /// Requested production function was not found among discovered functions in the file.
    #[error("no production function {identity} in {} (available: {available})", path.display())]
    UnknownProductionFunction {
        /// Comma-separated normalized identities available in the file.
        available: String,
        /// Function identity requested by the caller.
        identity: String,
        /// Source file searched.
        path: PathBuf,
    },
    /// `impl` block targeted a `Self` type syntax unsupported by canonical owner naming.
    #[error("unsupported impl owner {tokens} at line {line}")]
    UnsupportedImplOwner {
        /// One-based line number of the unsupported `Self` type.
        line: usize,
        /// Token rendering of the unsupported `Self` type.
        tokens: String,
    },
    /// Generic specialization argument on `Self` used unsupported syntax.
    #[error("unsupported impl specialization {tokens} at line {line}")]
    UnsupportedImplSpecialization {
        /// One-based line number of the specialization type.
        line: usize,
        /// Token rendering of the specialization type.
        tokens: String,
    },
    /// Generic argument on an implemented trait used unsupported carrier syntax.
    #[error("unsupported trait carrier {tokens} at line {line}")]
    UnsupportedTraitCarrier {
        /// One-based line number of the generic argument.
        line: usize,
        /// Token rendering of the generic argument.
        tokens: String,
    },
    /// Implemented trait used parenthesized `Fn(...)` arguments.
    #[error("unsupported trait owner {tokens} at line {line}")]
    UnsupportedTraitOwner {
        /// One-based line number of the trait path.
        line: usize,
        /// Token rendering of the trait path.
        tokens: String,
    },
    /// Source or external test file bytes were not valid UTF-8.
    #[error("{}", path.display())]
    Utf8AtPath {
        /// File path containing invalid UTF-8.
        path: PathBuf,
        /// Underlying UTF-8 error.
        #[source]
        source: Utf8Error,
    },
    /// Parsing a `verus!` wrapper macro body failed.
    #[error("Verus macro parse failed")]
    VerusMacroParse(#[source] verus_syn::Error),
    /// Parsing a `verus!` wrapper macro body while computing residual declarations failed.
    #[error("Verus parse")]
    VerusParse(#[source] verus_syn::Error),
    /// Workspace path or module-graph resolution failed.
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
}

impl SelectionError {
    /// Wrap a caller-supplied snapshot reader error into [`SelectionError::SourceRead`].
    #[inline]
    pub fn source_read<E>(error: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::SourceRead(Box::new(error))
    }
}

/// An executable declaration anchored in the working source under test.
#[derive(Debug, Eq, PartialEq)]
pub struct Function {
    /// Workspace-relative source file.
    pub file: SourcePath,
    /// Source-level qualified name, including any impl owner.
    pub identity: FunctionIdentity,
    /// Local function or method identifier reported by mutation discovery.
    pub name: String,
    /// Half-open UTF-8 byte range in the working source.
    pub span: FunctionSpan,
    /// Attributable public or private client test suites for this owner.
    pub suites: OwnerSuites,
    /// Whether the declaration came from a Verus macro.
    pub verus: bool,
}

/// Per-target external shorthand and canonical-prefix collision table for one [`TargetKey`].
#[derive(Clone, Debug, Default)]
pub(crate) struct TargetExternalCollisions {
    /// Canonical test prefixes shared by multiple distinct public owners across unit or property suites.
    pub ambiguous_canonicals: BTreeSet<TestPrefix>,
    /// Constructive completeness of this target's unselected source-file inventory.
    pub completeness: InventoryCompleteness,
    /// Shorthands disallowed in the external `property` target (shared by multiple owners or matching another owner's canonical prefix).
    pub property: BTreeSet<ExternalShorthand>,
    /// Shorthands disallowed in the external `unit` target (shared by multiple owners or matching another owner's canonical prefix).
    pub unit: BTreeSet<ExternalShorthand>,
}

/// Per-target external shorthand collisions keyed by [`TargetKey`].
pub(crate) type ExternalShorthandTable = BTreeMap<TargetKey, TargetExternalCollisions>;

/// Scope selected by this file comparison.
#[derive(Debug)]
pub struct Selection {
    /// Whether the selection is nonempty and covers every postimage and working executable.
    pub all_functions_selected: bool,
    /// Corresponding projection of the requested postimage.
    pub declarations_after: String,
    /// Parseable baseline source with selected executable definitions removed.
    pub declarations_before: String,
    /// Additional changes independently requiring declaration qualification.
    pub declarations_changed: bool,
    /// Deleted orphaned test modules admitted by this comparison.
    pub deleted_orphaned_suites: BTreeSet<SuiteKey>,
    /// Added or changed functions, including owners of changed named tests.
    pub functions: Vec<Function>,
}

/// Precomputed per-module public owners and O(M log M) ambiguity index for one parsed file.
struct ModuleOwners<'index> {
    /// Function identities whose test contract collides with another owner in the same module.
    ambiguous: BTreeSet<&'index FunctionIdentity>,
    /// Public non-proc-macro owners grouped by module path.
    public_by_module:
        BTreeMap<&'index [String], Vec<(&'index FunctionIdentity, &'index Definition)>>,
}

impl<'index> ModuleOwners<'index> {
    /// Precompute per-module public owners and prefix-collision ambiguities once per `Index`.
    fn from_index(current: &'index Index) -> Result<Self, SelectionError> {
        let mut by_module: BTreeMap<
            &'index [String],
            Vec<(&'index FunctionIdentity, &'index Definition)>,
        > = BTreeMap::new();
        let mut public_by_module: BTreeMap<
            &'index [String],
            Vec<(&'index FunctionIdentity, &'index Definition)>,
        > = BTreeMap::new();
        for (id, def) in &current.functions {
            by_module
                .entry(def.module.as_slice())
                .or_default()
                .push((id, def));
            if def.public && !def.proc_macro {
                public_by_module
                    .entry(def.module.as_slice())
                    .or_default()
                    .push((id, def));
            }
        }
        let mut ambiguous = BTreeSet::new();
        for entries in by_module.values() {
            let mut exact_counts: BTreeMap<&[String], usize> = BTreeMap::new();
            let mut public_entries: Vec<(&[String], &'index FunctionIdentity)> = Vec::new();
            for &(id, def) in entries {
                let count = exact_counts.entry(def.contract.as_slice()).or_insert(0);
                *count = count.wrapping_add(1);
                if def.public {
                    public_entries.push((def.contract.as_slice(), id));
                }
            }
            for &(id, def) in entries {
                if exact_counts
                    .get(def.contract.as_slice())
                    .copied()
                    .unwrap_or(0)
                    > 1
                {
                    ambiguous.insert(id);
                }
            }
            public_entries.sort_unstable();
            let mut stack: Vec<(&[String], &'index FunctionIdentity)> = Vec::new();
            for (contract, id) in public_entries {
                while let Some(&(top_contract, _)) = stack.last() {
                    if contract.starts_with(top_contract) {
                        break;
                    }
                    let _popped = stack.pop();
                }
                if let Some(&(_, top_id)) = stack.last() {
                    ambiguous.insert(top_id);
                    ambiguous.insert(id);
                }
                stack.push((contract, id));
            }
        }
        let mut by_canonical_prefix: BTreeMap<TestPrefix, BTreeSet<&'index FunctionIdentity>> =
            BTreeMap::new();
        for (id, def) in &current.functions {
            if !def.public || def.proc_macro {
                continue;
            }
            let unit = def
                .prefix("tests")
                .map_err(|source| SelectionError::InvalidTestPrefix {
                    identity: id.as_inner().clone(),
                    source,
                })?;
            let property =
                def.prefix("proptests")
                    .map_err(|source| SelectionError::InvalidTestPrefix {
                        identity: id.as_inner().clone(),
                        source,
                    })?;
            by_canonical_prefix.entry(unit).or_default().insert(id);
            by_canonical_prefix.entry(property).or_default().insert(id);
        }
        for ids in by_canonical_prefix.values() {
            if ids.len() > 1 {
                for &id in ids {
                    ambiguous.insert(id);
                }
            }
        }
        Ok(Self {
            ambiguous,
            public_by_module,
        })
    }
}

vstd::prelude::verus! {
    /// Completeness requires at least one selected identity and equal cardinality on both sides.
    /// The caller has independently resolved every selected identity in each inventory.
    #[inline]
    const fn complete_scope(selected: usize, postimage: usize, working: usize) -> (complete: bool)
        ensures complete == (selected != 0 && postimage == selected && working == postimage),
    {
        selected != 0 && selected == postimage && selected == working
    }
}

/// Select on the requested diff and resolve its identities against current source.
///
/// # Errors
///
/// Returns an error for ambiguous, deleted or unsupported function and test owners.
#[inline]
pub fn changed_functions(
    path: &SourcePath,
    module: &[String],
    before: &str,
    after: &str,
    working: &str,
) -> Result<Selection, SelectionError> {
    let old = Index::parse(module, before)?;
    let new = Index::parse(module, after)?;
    let current = Index::parse(module, working)?;
    select(path, old, new, &current)
}

/// Select using each revision's own production source and external test modules.
///
/// # Errors
///
/// Rejects unresolved file or module paths and any inconsistent source or test ownership.
#[inline]
pub fn select_source<Before, After, Working>(
    root: &Path,
    path: &Path,
    target: &Target,
    before: &Before,
    after: &After,
    working: &Working,
) -> Result<Selection, SelectionError>
where
    Before: Fn(&Path) -> Result<Option<Vec<u8>>, SelectionError> + ?Sized,
    After: Fn(&Path) -> Result<Option<Vec<u8>>, SelectionError> + ?Sized,
    Working: Fn(&Path) -> Result<Option<Vec<u8>>, SelectionError> + ?Sized,
{
    use std::path::Component;
    let (canonical, relative) = if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        let (canonical, normalized) = regular_relative_path(root, path)?;
        (canonical, SourcePath::try_from_path(&normalized)?)
    } else {
        captured_relative_path(root, path)?
    };
    if canonical.join(&relative) != target.source().file() {
        return Err(SelectionError::TargetDoesNotOwnSource {
            path: path.to_path_buf(),
        });
    }
    let owner = target.owner().unwrap_or_else(|| target.source());
    let owner_path = SourcePath::try_from_path(owner.file().strip_prefix(&canonical)?)?;
    let old = external::parse(owner, &canonical, relative.as_path(), before)?;
    let new = external::parse(owner, &canonical, relative.as_path(), after)?;
    let current = external::parse(owner, &canonical, relative.as_path(), working)?;
    let mut selected = select(&owner_path, old, new, &current)?;
    if target.owner().is_some() {
        // Executable declarations belong to the production file's own comparison.
        selected.declarations_changed = false;
        selected.declarations_before.clear();
        selected.declarations_after.clear();
    }
    Ok(selected)
}

/// Require the same scoped nominal bindings in the selected and working file.
pub(crate) fn same_nominal_names(selected: &str, working: &str) -> Result<bool, SelectionError> {
    use crate::{foundation::nominal_bindings, parser::parse_file};
    Ok(nominal_bindings(parse_file(selected)?)? == nominal_bindings(parse_file(working)?)?)
}

/// Compare nominal declarations using the same Rust/Verus parser as executable selection.
pub(crate) fn introduced_nominals(
    before: &str,
    after: &str,
) -> Result<BTreeSet<String>, SelectionError> {
    use crate::{foundation::introduced_nominal_syntax, parser::parse_file};
    Ok(introduced_nominal_syntax(
        parse_file(before)?,
        parse_file(after)?,
    )?)
}

/// Compute colliding canonical prefixes and shorthands for one target's indexed public owners.
fn build_target_collisions(
    owners: Vec<(FunctionIdentity, ClientPrefixes)>,
    incomplete_mods: Vec<Vec<String>>,
) -> TargetExternalCollisions {
    let mut unit_shorthands: BTreeMap<ExternalShorthand, BTreeSet<FunctionIdentity>> =
        BTreeMap::new();
    let mut prop_shorthands: BTreeMap<ExternalShorthand, BTreeSet<FunctionIdentity>> =
        BTreeMap::new();
    let mut all_canonicals: BTreeMap<TestPrefix, BTreeSet<FunctionIdentity>> = BTreeMap::new();
    let mut unit_canonicals: BTreeSet<TestPrefix> = BTreeSet::new();
    let mut prop_canonicals: BTreeSet<TestPrefix> = BTreeSet::new();
    for (identity, prefixes) in owners {
        let unit_canon = prefixes.unit().clone();
        let prop_canon = prefixes.property().clone();
        let shorthand = prefixes.external_shorthand().clone();
        unit_canonicals.insert(unit_canon.clone());
        prop_canonicals.insert(prop_canon.clone());
        all_canonicals
            .entry(unit_canon)
            .or_default()
            .insert(identity.clone());
        all_canonicals
            .entry(prop_canon)
            .or_default()
            .insert(identity.clone());
        unit_shorthands
            .entry(shorthand.clone())
            .or_default()
            .insert(identity.clone());
        prop_shorthands
            .entry(shorthand)
            .or_default()
            .insert(identity);
    }
    let mut collisions = TargetExternalCollisions {
        completeness: InventoryCompleteness::from_modules(incomplete_mods),
        ..TargetExternalCollisions::default()
    };
    for (canon, ids) in &all_canonicals {
        if ids.len() > 1 {
            collisions.ambiguous_canonicals.insert(canon.clone());
        }
    }
    for (shorthand, ids) in unit_shorthands {
        if ids.len() > 1 || unit_canonicals.contains(shorthand.as_test_prefix()) {
            collisions.unit.insert(shorthand);
        }
    }
    for (shorthand, ids) in prop_shorthands {
        if ids.len() > 1 || prop_canonicals.contains(shorthand.as_test_prefix()) {
            collisions.property.insert(shorthand);
        }
    }
    collisions
}

/// Collect per-target external test shorthands and canonical prefix ambiguities in `tests/unit`
/// or `tests/property` using distinct public owner identities.
///
/// Unselected files that fail to index mark their owning target `incomplete`, which disables
/// shorthand attribution for that target instead of aborting a scoped check or allowing a collision.
pub(crate) fn external_shorthand_table(
    root: &Path,
    targets: &[Target],
    selected_files: &BTreeSet<SourcePath>,
    working: &impl Fn(&Path) -> Result<Option<Vec<u8>>, SelectionError>,
) -> Result<ExternalShorthandTable, SelectionError> {
    type TargetOwnerEntries = BTreeMap<TargetKey, Vec<(FunctionIdentity, ClientPrefixes)>>;

    let mut by_target: TargetOwnerEntries = BTreeMap::new();
    let mut incomplete_targets: BTreeMap<TargetKey, Vec<Vec<String>>> = BTreeMap::new();
    for target in targets {
        if target.owner().is_some() {
            continue;
        }
        let Ok(relative) = target.source().file().strip_prefix(root) else {
            continue;
        };
        let key = target.key();
        let (canonical, rel) = match captured_relative_path(root, relative) {
            Ok(pair) => pair,
            Err(SelectionError::Path(_)) => {
                // `selected_files` holds validated `SourcePath`s, so a path failing
                // `SourcePath` validation cannot be selected; mark this target incomplete.
                incomplete_targets
                    .entry(key)
                    .or_default()
                    .push(target.module().to_vec());
                continue;
            }
            Err(err) => return Err(err),
        };
        let index = match external::parse(target.source(), &canonical, rel.as_path(), working) {
            Ok(parsed) => parsed,
            Err(err) => {
                if selected_files.contains(&rel) {
                    return Err(err);
                }
                incomplete_targets
                    .entry(key)
                    .or_default()
                    .push(target.module().to_vec());
                continue;
            }
        };
        let entry = by_target.entry(key).or_default();
        for (identity, definition) in &index.functions {
            if !definition.public || definition.proc_macro {
                continue;
            }
            let prefixes = ClientPrefixes::from_contract(&definition.module, &definition.contract)
                .map_err(|source| SelectionError::InvalidTestPrefix {
                    identity: identity.as_inner().clone(),
                    source,
                })?;
            entry.push((identity.clone(), prefixes));
        }
    }
    let mut table: ExternalShorthandTable = BTreeMap::new();
    for (key, owners) in by_target {
        let incomplete_mods = incomplete_targets.remove(&key).unwrap_or_default();
        table.insert(key, build_target_collisions(owners, incomplete_mods));
    }
    for (key, incomplete_mods) in incomplete_targets {
        table.insert(
            key,
            TargetExternalCollisions {
                completeness: InventoryCompleteness::from_modules(incomplete_mods),
                ..TargetExternalCollisions::default()
            },
        );
    }
    Ok(table)
}

/// Resolve every production function (public and private) in one captured working source file.
pub(crate) fn all_functions_in_source(
    root: &Path,
    path: &Path,
    target: &Target,
    working: &impl Fn(&Path) -> Result<Option<Vec<u8>>, SelectionError>,
) -> Result<Vec<Function>, SelectionError> {
    let (canonical, relative) = captured_relative_path(root, path)?;
    if target.owner().is_some() || target.source().file() != canonical.join(&relative) {
        return Err(SelectionError::ExpectedProductionSource {
            path: path.to_path_buf(),
        });
    }
    let index = external::parse(target.source(), &canonical, relative.as_path(), working)?;
    let owners = ModuleOwners::from_index(&index)?;
    index
        .functions
        .iter()
        .filter(|(_, definition)| {
            !(definition.proc_macro
                || (definition.name == "main"
                    && definition.module.is_empty()
                    && !definition.public))
        })
        .map(|(identity, definition)| {
            resolve_with(&relative, identity, definition, &index, &owners)
        })
        .collect()
}

/// Collapse whitespace around non-word punctuation so `Type < R >::f` matches `Type<R>::f`,
/// while preserving spacing around `as` in `<Type<T> as Trait>`, `<[T; N] as Trait>`, and
/// `<Foo as ::core::fmt::Display>` spellings.
fn normalize_identity(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    let mut prev_char: Option<char> = None;
    let chars: Vec<char> = raw.trim().chars().collect();
    for (index, &ch) in chars.iter().enumerate() {
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        let is_word = ch.is_alphanumeric() || ch == '_';
        let prev_word = prev_char.is_some_and(|prev| prev.is_alphanumeric() || prev == '_');
        let starts_as_keyword = matches!(prev_char, Some('>' | ']' | ')'))
            && ch == 'a'
            && index.checked_add(1).and_then(|pos| chars.get(pos)) == Some(&'s')
            && index
                .checked_add(2)
                .and_then(|pos| chars.get(pos))
                .is_some_and(|after| after.is_whitespace());
        let after_as_keyword = ch == ':' && out.ends_with(" as");
        if pending_space && ((prev_word && is_word) || starts_as_keyword || after_as_keyword) {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
        prev_char = Some(ch);
    }
    out
}

/// Return the non-zero character length of a double-quoted string literal (`"..."`) or
/// single-quoted character literal (`'x'`, `'\...'`) starting at `start`.
///
/// Returns `Ok(Some(len))` when a complete literal was matched, `Ok(None)` when `start` does
/// not begin a literal (including lifetimes such as `'a`), and `Err(())` for an unterminated
/// literal. Returning `NonZeroUsize` guarantees every caller advances strictly forward.
fn skip_literal(chars: &[char], start: usize) -> Result<Option<NonZeroUsize>, ()> {
    match chars.get(start) {
        Some(&'"') => {
            let mut len: usize = 1;
            while let Some(&ch) = start.checked_add(len).and_then(|idx| chars.get(idx)) {
                if ch == '\\' {
                    len = len.checked_add(2).ok_or(())?;
                } else if ch == '"' {
                    return len
                        .checked_add(1)
                        .and_then(NonZeroUsize::new)
                        .map(Some)
                        .ok_or(());
                } else {
                    len = len.checked_add(1).ok_or(())?;
                }
            }
            Err(())
        }
        Some(&'\'') => {
            if chars.get(start.wrapping_add(1)) == Some(&'\\') {
                let mut len: usize = 3;
                while let Some(&ch) = start.checked_add(len).and_then(|idx| chars.get(idx)) {
                    if ch == '\'' {
                        return len
                            .checked_add(1)
                            .and_then(NonZeroUsize::new)
                            .map(Some)
                            .ok_or(());
                    }
                    len = len.checked_add(1).ok_or(())?;
                }
                Err(())
            } else if chars.get(start.wrapping_add(2)) == Some(&'\'') {
                Ok(NonZeroUsize::new(3))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

/// Return whether angle brackets and const-generic braces in `normalized` are balanced,
/// ignoring `->` function arrows, string/char literals, and `<`/`>` inside `{...}` blocks.
fn is_balanced_angles(normalized: &str) -> bool {
    let chars: Vec<char> = normalized.chars().collect();
    let mut index: usize = 0;
    let mut angle_depth: usize = 0;
    let mut brace_depth: usize = 0;
    while let Some(&ch) = chars.get(index) {
        match skip_literal(&chars, index) {
            Ok(Some(consumed)) => {
                let Some(next) = index.checked_add(consumed.get()) else {
                    return false;
                };
                index = next;
                continue;
            }
            Err(()) => return false,
            Ok(None) => {}
        }
        if ch == '{' {
            let Some(next) = brace_depth.checked_add(1) else {
                return false;
            };
            brace_depth = next;
        } else if ch == '}' {
            let Some(next) = brace_depth.checked_sub(1) else {
                return false;
            };
            brace_depth = next;
        } else if brace_depth == 0 && ch == '<' {
            let Some(next) = angle_depth.checked_add(1) else {
                return false;
            };
            angle_depth = next;
        } else if brace_depth == 0
            && ch == '>'
            && index.checked_sub(1).and_then(|prev| chars.get(prev)) != Some(&'-')
        {
            let Some(next) = angle_depth.checked_sub(1) else {
                return false;
            };
            angle_depth = next;
        } else {
            // Non-bracket characters, `->` arrows, and const-block operators do not alter generic depth.
        }
        let Some(next) = index.checked_add(1) else {
            return false;
        };
        index = next;
    }
    angle_depth == 0 && brace_depth == 0
}

/// Advance past a balanced `<...>` generic argument list starting at `start`, ignoring `->`
/// arrows, string/char literals, and `<`/`>` inside `{...}` const-generic blocks.
fn skip_balanced_generic(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'<') {
        return None;
    }
    let mut angle_depth: usize = 1;
    let mut brace_depth: usize = 0;
    let mut index = start.checked_add(1)?;
    while let Some(&ch) = chars.get(index) {
        if let Some(consumed) = skip_literal(chars, index).ok()? {
            index = index.checked_add(consumed.get())?;
            continue;
        }
        if ch == '{' {
            brace_depth = brace_depth.checked_add(1)?;
        } else if ch == '}' {
            brace_depth = brace_depth.checked_sub(1)?;
        } else if brace_depth == 0 && ch == '<' {
            angle_depth = angle_depth.checked_add(1)?;
        } else if brace_depth == 0
            && ch == '>'
            && index.checked_sub(1).and_then(|prev| chars.get(prev)) != Some(&'-')
        {
            angle_depth = angle_depth.checked_sub(1)?;
            if angle_depth == 0 {
                return index.checked_add(1);
            }
        } else {
            // Non-bracket characters, `->` arrows, and const-block operators stay inside the generic list.
        }
        index = index.checked_add(1)?;
    }
    None
}

/// Match `query` against `candidate`, allowing omitted balanced `<...>` type generics
/// while requiring balanced brackets and exact matches for all supplied generics, literals,
/// and `{...}` const-generic blocks.
fn matches_with_omitted_generics(candidate: &str, query: &str) -> bool {
    if !is_balanced_angles(query) {
        return false;
    }
    let cand_chars: Vec<char> = candidate.chars().collect();
    let query_chars: Vec<char> = query.chars().collect();
    let mut cand_idx: usize = 0;
    let mut query_idx: usize = 0;
    let mut brace_depth: usize = 0;
    let mut prev_word = false;
    while cand_idx < cand_chars.len() || query_idx < query_chars.len() {
        if let Ok(Some(cand_len)) = skip_literal(&cand_chars, cand_idx) {
            let Ok(Some(query_len)) = skip_literal(&query_chars, query_idx) else {
                return false;
            };
            let (Some(next_cand), Some(next_query)) = (
                cand_idx.checked_add(cand_len.get()),
                query_idx.checked_add(query_len.get()),
            ) else {
                return false;
            };
            if cand_chars.get(cand_idx..next_cand) != query_chars.get(query_idx..next_query) {
                return false;
            }
            cand_idx = next_cand;
            query_idx = next_query;
            prev_word = false;
            continue;
        }
        if brace_depth == 0
            && cand_chars.get(cand_idx) == Some(&'<')
            && prev_word
            && query_chars.get(query_idx) != Some(&'<')
        {
            let Some(next_cand) = skip_balanced_generic(&cand_chars, cand_idx) else {
                return false;
            };
            cand_idx = next_cand;
            prev_word = false;
            continue;
        }
        let (Some(&cand_ch), Some(&query_ch)) =
            (cand_chars.get(cand_idx), query_chars.get(query_idx))
        else {
            return false;
        };
        if cand_ch != query_ch {
            return false;
        }
        if cand_ch == '{' {
            let Some(next) = brace_depth.checked_add(1) else {
                return false;
            };
            brace_depth = next;
        } else if cand_ch == '}' {
            let Some(next) = brace_depth.checked_sub(1) else {
                return false;
            };
            brace_depth = next;
        } else {
            // Other matched characters do not change const-generic brace depth.
        }
        prev_word = cand_ch.is_alphanumeric() || cand_ch == '_';
        let (Some(next_cand), Some(next_query)) =
            (cand_idx.checked_add(1), query_idx.checked_add(1))
        else {
            return false;
        };
        cand_idx = next_cand;
        query_idx = next_query;
    }
    true
}

/// Resolve an exact production identity using only the captured working source.
pub(crate) fn named_function(
    root: &Path,
    path: &Path,
    target: &Target,
    identity: &str,
    working: &impl Fn(&Path) -> Result<Option<Vec<u8>>, SelectionError>,
) -> Result<Function, SelectionError> {
    let (canonical, relative) = captured_relative_path(root, path)?;
    if target.owner().is_some() || target.source().file() != canonical.join(&relative) {
        return Err(SelectionError::ExpectedProductionSource {
            path: path.to_path_buf(),
        });
    }
    let index = external::parse(target.source(), &canonical, relative.as_path(), working)?;
    if let Ok(exact_key) = FunctionIdentity::try_new(identity.to_owned())
        && let Some(function) = index.functions.get(&exact_key)
    {
        return resolve(&relative, &exact_key, function, &index);
    }
    let normalized_query = normalize_identity(identity);
    let normalized_matches: Vec<_> = index
        .functions
        .iter()
        .filter(|&(key, _)| normalize_identity(key.as_inner()) == normalized_query)
        .collect();
    match normalized_matches.as_slice() {
        [(key, function)] => return resolve(&relative, key, function, &index),
        [] => {}
        many => {
            let matches = many
                .iter()
                .map(|&(key, _)| normalize_identity(key.as_inner()))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(SelectionError::AmbiguousFunction {
                identity: identity.to_owned(),
                matches,
                path: path.to_path_buf(),
            });
        }
    }
    let stripped_matches: Vec<_> = if is_balanced_angles(&normalized_query) {
        index
            .functions
            .iter()
            .filter(|&(key, _)| {
                matches_with_omitted_generics(
                    &normalize_identity(key.as_inner()),
                    &normalized_query,
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    match stripped_matches.as_slice() {
        [(key, function)] => resolve(&relative, key, function, &index),
        [] => {
            if index.functions.is_empty() {
                Err(SelectionError::NoFunctionsDiscovered {
                    identity: identity.to_owned(),
                    path: path.to_path_buf(),
                })
            } else {
                let available = index
                    .functions
                    .keys()
                    .map(|key| normalize_identity(key.as_inner()))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(SelectionError::UnknownProductionFunction {
                    available,
                    identity: identity.to_owned(),
                    path: path.to_path_buf(),
                })
            }
        }
        many => {
            let matches = many
                .iter()
                .map(|&(key, _)| normalize_identity(key.as_inner()))
                .collect::<Vec<_>>()
                .join(", ");
            Err(SelectionError::AmbiguousFunction {
                identity: identity.to_owned(),
                matches,
                path: path.to_path_buf(),
            })
        }
    }
}

/// Resolve one concrete edit from a policy against the actual source byte range.
///
/// # Errors
///
/// Rejects out-of-file or cross-function edits and ambiguous or non-production owners.
#[inline]
pub fn resolve_edit(
    root: &Path,
    path: &Path,
    target: &Target,
    working: &str,
    span: EditSpan,
) -> Result<Function, SelectionError> {
    let (canonical, relative) = regular_relative_path(root, path)?;
    resolve_edit_at(&canonical, &relative, target, working, span, &|file| {
        external::working_file(&canonical, &relative, working, file)
    })
}

/// Resolve the owner from an immutable working image, including external test suites.
pub(crate) fn resolve_edit_at(
    root: &Path,
    path: &Path,
    target: &Target,
    working: &str,
    edit_span: EditSpan,
    read: &impl Fn(&Path) -> Result<Option<Vec<u8>>, SelectionError>,
) -> Result<Function, SelectionError> {
    let (canonical, relative) = captured_relative_path(root, path)?;
    if target.source().file() != canonical.join(&relative)
        || target.owner().is_some()
        || working.get(edit_span.range()).is_none()
    {
        return Err(SelectionError::InvalidEditSpan {
            end: *edit_span.end(),
            path: relative,
            start: *edit_span.start(),
        });
    }
    let index = external::parse(target.source(), &canonical, relative.as_path(), read)?;
    let owners: Vec<_> = index
        .functions
        .iter()
        .filter(|(_, function)| contains_edit(function.span, edit_span))
        .collect();
    let [(name, owner)] = owners.as_slice() else {
        return Err(SelectionError::ExpectedOneEditOwner { path: relative });
    };
    resolve(&relative, name, owner, &index)
}

/// Resolve a snapshot root and workspace-relative source path without consulting live files.
fn captured_relative_path(
    root: &Path,
    path: &Path,
) -> Result<(PathBuf, SourcePath), SelectionError> {
    use crate::workspace::graph::{normalize_relative, workspace_relative};
    use std::{fs, io::ErrorKind};
    let canonical = match fs::canonicalize(root) {
        Ok(real) => real,
        Err(error) if error.kind() == ErrorKind::NotFound && root.is_absolute() => {
            root.to_path_buf()
        }
        Err(error) => return Err(SelectionError::Io(error)),
    };
    let raw = workspace_relative(root, &canonical, path)?;
    let normalized = normalize_relative(raw, false, path)?;
    Ok((canonical, SourcePath::try_from_path(&normalized)?))
}

/// Select public owners of added, modified, or deleted test modules, returning genuinely deleted orphans.
fn select_changed_suites(
    old: &Index,
    new: &Index,
    selected: &mut BTreeSet<FunctionIdentity>,
) -> Result<BTreeSet<SuiteKey>, SelectionError> {
    let mut deleted_orphaned_suites = BTreeSet::new();
    for key in old.suites.keys().chain(
        new.suites
            .keys()
            .filter(|key| !old.suites.contains_key(*key)),
    ) {
        let after_suite = new.suites.get(key);
        // Unchanged pre-existing suites (including untouched orphans) are
        // intentionally skipped; new or modified retained orphans fail closed.
        if old.suites.get(key) == after_suite {
            continue;
        }
        // A pre-existing root test container emptied by deleting its child
        // modules (e.g. `mod tests {}` or an empty `src/tests.rs`) with an
        // unchanged header does not claim all public owners in the module;
        // each deleted child suite is handled individually above or below.
        if key.owner().is_empty()
            && let Some(after_body) = after_suite
            && !old.suites.contains_key(key)
        {
            let prefix = format!("{after_body} ");
            if old.suites.iter().any(|(prior_key, prior_body)| {
                prior_key.module() == key.module()
                    && prior_key.class() == key.class()
                    && prior_body.starts_with(&prefix)
            }) {
                continue;
            }
        }
        let mut owners = new
            .functions
            .iter()
            .filter(|(_, definition)| {
                definition.public
                    && definition.module.as_slice() == key.module()
                    && definition.contract.starts_with(key.owner())
            })
            .peekable();
        if owners.peek().is_none() {
            // Skipping genuinely deleted suites with no matching public owner
            // is sound: deleted public functions already returned
            // `DeletedFunction`, and public functions narrowed to private are
            // selected via their changed fingerprint. A container whose direct
            // items were removed while child suites remain is NOT deleted.
            let has_retained_descendant = new.suites.keys().any(|retained| {
                retained.module() == key.module()
                    && retained.class() == key.class()
                    && retained.owner().starts_with(key.owner())
            });
            if after_suite.is_none() && !has_retained_descendant {
                let _inserted = deleted_orphaned_suites.insert(key.clone());
                continue;
            }
            let candidates: Vec<String> = new
                .functions
                .values()
                .filter(|definition| {
                    definition.public && definition.module.as_slice() == key.module()
                })
                .map(|definition| definition.contract.join("::"))
                .collect();
            if candidates.is_empty() {
                return Err(SelectionError::TestModuleNoPublicOwner { label: key.label() });
            }
            return Err(SelectionError::TestModuleNoMatchingPublicOwner {
                candidates: candidates.join(", "),
                label: key.label(),
            });
        }
        selected.extend(owners.map(|(name, _)| name.clone()));
    }
    Ok(deleted_orphaned_suites)
}

/// Compare indexed revisions and project selected identities onto the working source.
fn select(
    path: &SourcePath,
    old: Index,
    new: Index,
    current: &Index,
) -> Result<Selection, SelectionError> {
    let mut selected = BTreeSet::new();
    let mut deleted_private: Vec<(&FunctionIdentity, &[String])> = Vec::new();
    for (name, definition) in &old.functions {
        if !new.functions.contains_key(name) {
            if definition.public {
                return Err(SelectionError::DeletedFunction {
                    identity: name.as_inner().to_owned(),
                });
            }
            deleted_private.push((name, definition.module.as_slice()));
        }
    }
    for (name, function) in &new.functions {
        if old
            .functions
            .get(name)
            .is_none_or(|prior| prior.fingerprint != function.fingerprint)
        {
            selected.insert(name.clone());
        }
    }
    let deleted_orphaned_suites = select_changed_suites(&old, &new, &mut selected)?;
    for (name, module) in deleted_private {
        let module_has_selected = selected.iter().any(|identity| {
            new.functions
                .get(identity)
                .is_some_and(|definition| definition.module.as_slice() == module)
        });
        if module_has_selected {
            continue;
        }
        let mut public_owners = new
            .functions
            .iter()
            .filter(|(_, definition)| definition.public && definition.module.as_slice() == module)
            .peekable();
        if public_owners.peek().is_none() {
            return Err(SelectionError::DeletedFunction {
                identity: name.as_inner().to_owned(),
            });
        }
        selected.extend(public_owners.map(|(owner, _)| owner.clone()));
    }
    let all_functions_selected =
        complete_scope(selected.len(), new.functions.len(), current.functions.len());
    let owners = ModuleOwners::from_index(current)?;
    let mut functions = Vec::with_capacity(selected.len());
    for identity in selected {
        let definition = current.functions.get(&identity).ok_or_else(|| {
            SelectionError::FunctionMissingInCurrent {
                identity: identity.as_inner().to_owned(),
            }
        })?;
        functions.push(resolve_with(path, &identity, definition, current, &owners)?);
    }
    Ok(Selection {
        all_functions_selected,
        functions,
        declarations_changed: old.declarations != new.declarations,
        declarations_before: old.declarations,
        declarations_after: new.declarations,
        deleted_orphaned_suites,
    })
}

/// Resolve direct public contracts or widen a private helper to its module’s public contracts.
fn resolve(
    path: &SourcePath,
    identity: &FunctionIdentity,
    function: &Definition,
    current: &Index,
) -> Result<Function, SelectionError> {
    let owners = ModuleOwners::from_index(current)?;
    resolve_with(path, identity, function, current, &owners)
}

/// Resolve one function using precomputed per-module owner and ambiguity tables.
fn resolve_with(
    path: &SourcePath,
    identity: &FunctionIdentity,
    function: &Definition,
    current: &Index,
    owners: &ModuleOwners<'_>,
) -> Result<Function, SelectionError> {
    if !function.public
        && current.suites.keys().any(|key| {
            (key.module(), key.owner())
                == (function.module.as_slice(), function.contract.as_slice())
        })
    {
        return Err(SelectionError::PrivateDirectTestModule {
            identity: identity.as_inner().to_owned(),
        });
    }
    let mut clients = Vec::new();
    if let Some(module_publics) = owners.public_by_module.get(function.module.as_slice()) {
        for &(id, owner) in module_publics {
            if function.public && id != identity {
                continue;
            }
            if owners.ambiguous.contains(id) {
                return Err(SelectionError::AmbiguousTestOwner {
                    identity: id.as_inner().to_owned(),
                });
            }
            clients.push(
                ClientPrefixes::from_contract(&owner.module, &owner.contract).map_err(
                    |source| SelectionError::InvalidTestPrefix {
                        identity: id.as_inner().clone(),
                        source,
                    },
                )?,
            );
        }
    }
    let suites = if function.public {
        OwnerSuites::Public(clients.into_iter().next())
    } else {
        OwnerSuites::Private(clients)
    };
    // A private function can still be killed by proof; no direct suites may
    // be invented for it. The caller must reject an empty suite on a survivor.
    Ok(Function {
        file: path.clone(),
        identity: identity.clone(),
        name: function.name.clone(),
        span: function.span,
        suites,
        verus: function.verus,
    })
}

/// Report whether an item is excluded from active `--all-features` host production discovery.
pub(crate) fn is_excluded_item(attrs: &[verus_syn::Attribute]) -> bool {
    index::excluded(attrs)
}

#[cfg(test)]
mod tests {
    mod all_functions_in_source {
        #![expect(
            clippy::expect_used,
            reason = "fixture target and source must resolve cleanly"
        )]
        use super::super::{all_functions_in_source, source_targets_at};
        use crate::workspace::{PathError, WorkspaceError};
        use serde_json::json;
        use std::path::Path;

        #[test]
        fn collects_public_and_private_functions_while_skipping_entrypoints_and_non_production() {
            let root = Path::new("/all_fns");
            let file = Path::new("src/lib.rs");
            let test_file = Path::new("src/tests.rs");
            let source = "#[proc_macro] pub fn shim() {}\nfn main() {}\npub fn alpha() -> u8 { helper() }\nfn helper() -> u8 { 1 }\nmod sub { pub fn entry() {} fn main() {} }\n#[cfg(test)] mod tests;\n";
            let tests = "mod alpha { #[test] fn ok() {} }\n";
            let read = |path: &Path| {
                Ok(if path == file {
                    Some(source.as_bytes().to_vec())
                } else if path == test_file {
                    Some(tests.as_bytes().to_vec())
                } else {
                    None
                })
            };
            let metadata = json!({
                "workspace_members": ["pkg"],
                "packages": [{
                    "id": "pkg",
                    "name": "pkg",
                    "manifest_path": root.join("Cargo.toml"),
                    "targets": [{"name": "pkg", "kind": ["lib"], "src_path": root.join(file)}]
                }]
            });
            let read_ws = |path: &Path| read(path).map_err(WorkspaceError::source_read);
            let prod_targets = source_targets_at(root, file, &metadata, &read_ws).expect("prod");
            let test_targets =
                source_targets_at(root, test_file, &metadata, &read_ws).expect("tests");
            let prod = prod_targets.first().expect("one prod target");
            let test_target = test_targets.first().expect("one test target");

            let selected = all_functions_in_source(root, file, prod, &read).expect("all fns");
            let names: Vec<&str> = selected
                .iter()
                .map(|item| item.identity.as_inner().as_str())
                .collect();
            assert_eq!(names, vec!["alpha", "helper", "sub::entry", "sub::main"]);

            let _err1 = all_functions_in_source(root, test_file, test_target, &read)
                .expect_err("test file must be rejected");
            let _err2 = all_functions_in_source(root, test_file, prod, &read)
                .expect_err("mismatched file must be rejected");
            let _err3 = all_functions_in_source(root, Path::new("../outside.rs"), prod, &read)
                .expect_err("outside path must be rejected");
            let bad_read = |_path: &Path| Ok(Some(b"fn broken( {".to_vec()));
            let _err4 = all_functions_in_source(root, file, prod, &bad_read)
                .expect_err("invalid syntax must be rejected");
            let backslash_err =
                all_functions_in_source(root, Path::new("src\\lib.rs"), prod, &read)
                    .expect_err("backslash path must fail SourcePath validation");
            assert!(matches!(
                backslash_err,
                super::super::SelectionError::Path(PathError::Invalid {
                    path,
                    source: path_err,
                }) if path == Path::new("src\\lib.rs") && !path_err.to_string().is_empty()
            ));
        }
    }

    mod introduced_nominals {
        use super::super::{BTreeSet, introduced_nominals};

        #[test]
        fn reports_only_new_nominal_names() {
            use super::super::SelectionError;
            use crate::foundation::FoundationError;
            assert_eq!(
                introduced_nominals("struct Existing;", "struct Existing;").ok(),
                Some(BTreeSet::new())
            );
            assert_eq!(
                introduced_nominals("struct Existing;", "struct Existing; struct Added;").ok(),
                Some(BTreeSet::from([String::from("Added")]))
            );
            assert!(matches!(
                introduced_nominals("struct Existing;", "struct Renamed;"),
                Err(SelectionError::Foundation(
                    FoundationError::NominalBindingChanged { name }
                )) if name == "Existing"
            ));
        }
    }

    mod named_function {
        #[test]
        fn resolves_exact_public_and_private_owners() {
            super::super::test_support::named("first");
        }
    }

    mod same_nominal_names {
        use super::super::same_nominal_names;

        #[test]
        fn compares_nominal_bindings() {
            let selected = "struct Record;";
            assert_eq!(
                same_nominal_names(selected, "struct Record { value: u8 }").ok(),
                Some(true)
            );
            assert_eq!(
                same_nominal_names(selected, "struct Renamed;").ok(),
                Some(false)
            );
        }
    }

    mod select_source {
        #[test]
        fn keeps_the_parent_child_and_working_sources_distinct() {
            super::super::test_support::historical_source("parser");
        }
    }

    mod resolve_edit_at {
        #[test]
        fn uses_captured_sibling_suites() {
            super::super::test_support::captured_edit("entry");
        }
    }

    mod resolve_edit {
        #[test]
        fn resolves_only_an_edit_entirely_inside_its_declared_function() {
            super::super::test_support::policy_edits("one");
        }

        #[test]
        #[expect(clippy::expect_used, reason = "deterministic temp crate fixture")]
        fn reports_normalized_relative_path_on_out_of_bounds_edit_span() {
            use super::super::{EditSpan, SelectionError, resolve_edit, source_targets};
            use serde_json::json;
            use std::fs;
            use std::path::Path;

            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path();
            fs::create_dir_all(root.join("src")).expect("src");
            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            )
            .expect("Cargo.toml");
            let src = "pub fn demo() -> u8 { 1 }\n";
            fs::write(root.join("src/lib.rs"), src).expect("lib.rs");
            let metadata = json!({
                "workspace_members": ["demo"],
                "packages": [{
                    "id": "demo",
                    "name": "demo",
                    "targets": [{"name": "demo", "kind": ["lib"], "src_path": root.join("src/lib.rs")}]
                }]
            });
            let targets =
                source_targets(root, Path::new("src/lib.rs"), &metadata).expect("targets");
            let target = targets.first().expect("lib target");
            let oob = EditSpan::new(src.len(), usize::MAX).expect("nonempty out-of-bounds span");
            let err = resolve_edit(root, Path::new("./src/lib.rs"), target, src, oob)
                .expect_err("out-of-bounds edit must fail");
            assert!(matches!(
                err,
                SelectionError::InvalidEditSpan {
                    end: usize::MAX,
                    path,
                    start,
                } if start == src.len() && path.as_path() == Path::new("src/lib.rs")
            ));
        }
    }

    /// Scope derived from a requested before/after source comparison.
    mod changed_functions {
        #[test]
        fn selects_only_affected_owners_and_relocates_the_working_span() {
            super::super::test_support::check_selection("reader", "writer", 7, 11);
        }

        #[test]
        #[expect(clippy::expect_used, reason = "both valid Rust revisions must parse")]
        fn keeps_untouched_owners_when_ordinary_rust_requires_parser_escapes() {
            use super::super::changed_functions;

            let before = "use crate::group::Item; pub fn a() -> u8 { let open = 1; open } pub fn b() -> u8 { 1 }";
            let after = before.replace("b() -> u8 { 1 }", "b() -> u8 { assert() }");
            let selected = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                &after,
                &after,
            )
            .expect("valid sources");
            assert!(!selected.declarations_changed);
            let mut names = selected
                .functions
                .iter()
                .map(|item| item.identity.as_inner().as_str());
            assert_eq!(names.next(), Some("b"));
            assert_eq!(names.next(), None);
        }

        #[test]
        fn rejects_invalid_function_identity_and_test_prefix_module_segments() {
            use super::super::{
                BadFunctionIdentity, BadPrefixPath, FunctionIdentityError, SelectionError,
                TestPrefixError, changed_functions,
            };

            let before = "pub fn f() -> u8 { 1 }";
            let after = "pub fn f() -> u8 { 2 }";

            let lib_path = super::super::test_support::source_path("src/lib.rs");
            let id_err =
                changed_functions(&lib_path, &[String::from(" bad")], before, after, after);
            assert!(matches!(
                id_err,
                Err(SelectionError::InvalidFunctionIdentity {
                    identity,
                    source: FunctionIdentityError::ValidFunctionIdentity(BadFunctionIdentity),
                }) if identity == " bad::f"
            ));

            let prefix_err = changed_functions(
                &lib_path,
                &[String::from("bad::path")],
                before,
                after,
                after,
            );
            assert!(matches!(
                prefix_err,
                Err(SelectionError::InvalidTestPrefix {
                    identity,
                    source: TestPrefixError::ValidPrefixPath(BadPrefixPath::InvalidSegment),
                }) if identity == "bad::path::f"
            ));
        }

        #[test]
        fn rejects_unparseable_before_revision() {
            use super::super::{SelectionError, changed_functions};

            let valid = "pub fn alpha() -> u8 { 1 }\n";
            let invalid = "pub fn alpha( {";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                invalid,
                valid,
                valid,
            );

            assert!(
                matches!(&result, Err(SelectionError::Parse(_))),
                "invalid before source must fail to parse, got {result:?}"
            );
        }

        #[test]
        fn rejects_unparseable_after_revision() {
            use super::super::{SelectionError, changed_functions};

            let valid = "pub fn alpha() -> u8 { 1 }\n";
            let invalid = "pub fn alpha( {";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                valid,
                invalid,
                valid,
            );

            assert!(
                matches!(&result, Err(SelectionError::Parse(_))),
                "invalid after source must fail to parse, got {result:?}"
            );
        }

        #[test]
        fn rejects_unparseable_working_revision() {
            use super::super::{SelectionError, changed_functions};

            let valid = "pub fn alpha() -> u8 { 1 }\n";
            let invalid = "pub fn alpha( {";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                valid,
                valid,
                invalid,
            );

            assert!(
                matches!(&result, Err(SelectionError::Parse(_))),
                "invalid working source must fail to parse, got {result:?}"
            );
        }

        #[test]
        fn widens_deleted_private_helper_only_to_public_owners_when_other_private_helpers_remain() {
            use super::super::changed_functions;

            let before =
                "pub fn alpha() -> u8 { 1 }\nfn keep() -> u8 { 2 }\nfn gone() -> u8 { 3 }\n";
            let after = "pub fn alpha() -> u8 { 1 }\nfn keep() -> u8 { 2 }\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if !selected.all_functions_selected
                            && !selected.declarations_changed
                            && selected
                                .functions
                                .iter()
                                .map(|item| item.identity.as_str())
                                .eq(["alpha"])
                ),
                "deleting a private helper must widen only to public owners, got {result:?}"
            );
        }

        #[test]
        fn allows_deleting_orphaned_test_module_with_sibling_public_owner() {
            use super::super::changed_functions;

            let before = concat!(
                "pub fn alpha() -> u8 { 1 }\n",
                "#[cfg(test)] mod proptests { mod alpha { #[test] fn prop() {} } }\n",
                "#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } mod orphan { #[test] fn stale() {} } }\n",
                "mod inner { pub fn beta() -> u8 { 2 } #[cfg(test)] mod tests { mod beta { #[test] fn ok() {} } } }\n",
            );
            let after = concat!(
                "pub fn alpha() -> u8 { 1 }\n",
                "#[cfg(test)] mod proptests { mod alpha { #[test] fn prop() {} } }\n",
                "#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } }\n",
                "mod inner { pub fn beta() -> u8 { 2 } #[cfg(test)] mod tests { mod beta { #[test] fn ok() {} } } }\n",
            );
            let expected = super::super::SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            );

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if !selected.all_functions_selected
                            && !selected.declarations_changed
                            && selected.deleted_orphaned_suites.len() == 1
                            && selected.deleted_orphaned_suites.contains(&expected)
                            && selected.functions.is_empty()
                ),
                "deleting an orphaned test module with sibling public owners must succeed, got {result:?}"
            );
        }

        #[test]
        fn allows_deleting_orphaned_test_module_without_public_owners() {
            use super::super::changed_functions;

            let before = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after = "fn helper() -> u8 { 1 }\n";
            let expected = super::super::SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            );

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if !selected.all_functions_selected
                            && !selected.declarations_changed
                            && selected.deleted_orphaned_suites.len() == 1
                            && selected.deleted_orphaned_suites.contains(&expected)
                            && selected.functions.is_empty()
                ),
                "deleting an orphaned test module with no public owners must succeed, got {result:?}"
            );
        }

        #[test]
        fn allows_deleting_sole_orphan_leaving_empty_test_container_with_public_owner() {
            use super::super::changed_functions;

            let before = "pub fn root_fn() -> u8 { 1 }\n#[cfg(test)] mod tests { mod root_fn { #[test] fn ok() {} } }\nmod inner { pub fn alpha() -> u8 { 2 } #[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } } }\n";
            let after = "pub fn root_fn() -> u8 { 1 }\n#[cfg(test)] mod tests { mod root_fn { #[test] fn ok() {} } }\nmod inner { pub fn alpha() -> u8 { 2 } #[cfg(test)] mod tests {} }\n";
            let expected = super::super::SuiteKey::new(
                vec!["inner".to_owned()],
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            );

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if !selected.all_functions_selected
                            && !selected.declarations_changed
                            && selected.deleted_orphaned_suites.len() == 1
                            && selected.deleted_orphaned_suites.contains(&expected)
                            && selected.functions.is_empty()
                ),
                "deleting sole orphan leaving empty mod tests must not select public owners, got {result:?}"
            );
        }

        #[test]
        fn selects_public_owner_when_deleting_direct_root_test_container() {
            use super::super::changed_functions;

            let before =
                "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { #[test] fn direct() {} }\n";
            let after = "pub fn alpha() -> u8 { 1 }\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if selected.all_functions_selected
                            && selected.deleted_orphaned_suites.is_empty()
                            && selected
                                .functions
                                .iter()
                                .map(|item| item.identity.as_str())
                                .eq(["alpha"])
                ),
                "deleting a root test container with direct tests must select public owners, got {result:?}"
            );
        }

        #[test]
        fn allows_deleting_sole_orphan_leaving_empty_test_container_without_public_owners() {
            use super::super::changed_functions;

            let before = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests {}\n";
            let expected = super::super::SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            );

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if !selected.all_functions_selected
                            && !selected.declarations_changed
                            && selected.deleted_orphaned_suites.len() == 1
                            && selected.deleted_orphaned_suites.contains(&expected)
                            && selected.functions.is_empty()
                ),
                "deleting sole orphan leaving empty mod tests without public owners must succeed, got {result:?}"
            );
        }

        #[test]
        fn selects_public_owner_when_emptying_direct_tests_in_root_container() {
            use super::super::changed_functions;

            let before =
                "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { #[test] fn direct() {} }\n";
            let after = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests {}\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if selected.all_functions_selected
                            && selected.deleted_orphaned_suites.is_empty()
                            && selected
                                .functions
                                .iter()
                                .map(|item| item.identity.as_str())
                                .eq(["alpha"])
                ),
                "emptying direct root tests must still select public owners, got {result:?}"
            );
        }

        #[test]
        fn selects_public_owner_when_adding_direct_item_to_emptied_test_container() {
            use super::super::changed_functions;

            let before = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { const X: u8 = 1; }\n";
            let expected = super::super::SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            );

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if selected.all_functions_selected
                            && selected.deleted_orphaned_suites.contains(&expected)
                            && selected
                                .functions
                                .iter()
                                .map(|item| item.identity.as_str())
                                .eq(["alpha"])
                ),
                "adding direct item to emptied test container must select public owners, got {result:?}"
            );
        }

        #[test]
        fn selects_public_owner_when_changing_header_of_emptied_test_container() {
            use super::super::changed_functions;

            let before = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} } }\n";
            let after =
                "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] #[allow(dead_code)] mod tests {}\n";
            let expected = super::super::SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            );

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if selected.all_functions_selected
                            && selected.deleted_orphaned_suites.contains(&expected)
                            && selected
                                .functions
                                .iter()
                                .map(|item| item.identity.as_str())
                                .eq(["alpha"])
                ),
                "changing header of emptied test container must select public owners, got {result:?}"
            );
        }

        #[test]
        fn rejects_empty_root_container_with_different_suite_class_after_orphan_deletion() {
            use super::super::{SelectionError, changed_functions};

            let before = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod proptests { mod orphan { #[test] fn stale() {} } }\n";
            let after = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests {}\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Err(SelectionError::TestModuleNoPublicOwner { label }) if label == "tests"
                ),
                "switching empty root container class must fail closed, got {result:?}"
            );
        }

        #[test]
        fn rejects_emptying_retained_orphan_container_with_child_suite_and_sibling_owner() {
            use super::super::{SelectionError, changed_functions};

            let before = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} mod child { #[test] fn nested() {} } } }\n";
            let after = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { mod child { #[test] fn nested() {} } } }\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Err(SelectionError::TestModuleNoMatchingPublicOwner { candidates, label })
                        if candidates == "alpha" && label == "tests::orphan"
                ),
                "removing direct items from a retained orphan container with children must fail closed, got {result:?}"
            );
        }

        #[test]
        fn rejects_emptying_retained_orphan_container_with_child_suite_without_public_owners() {
            use super::super::{SelectionError, changed_functions};

            let before = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn stale() {} mod child { #[test] fn nested() {} } } }\n";
            let after = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { mod child { #[test] fn nested() {} } } }\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Err(SelectionError::TestModuleNoPublicOwner { label })
                        if label == "tests::orphan"
                ),
                "removing direct items from a retained orphan container without public owners must fail closed, got {result:?}"
            );
        }

        #[test]
        fn rejects_adding_new_empty_test_container_without_public_owners() {
            use super::super::{SelectionError, changed_functions};

            let before = "fn helper() -> u8 { 1 }\n";
            let after = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests {}\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Err(SelectionError::TestModuleNoPublicOwner { label }) if label == "tests"
                ),
                "adding a brand-new empty test container without public owners must fail closed, got {result:?}"
            );
        }

        #[test]
        fn rejects_deleting_nested_orphan_leaving_empty_parent_orphan() {
            use super::super::{SelectionError, changed_functions};

            let before = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod parent { mod orphan { #[test] fn stale() {} } } }\n";
            let after = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod parent {} }\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Err(SelectionError::TestModuleNoMatchingPublicOwner { candidates, label })
                        if candidates == "alpha" && label == "tests::parent"
                ),
                "leaving an empty nested orphan module must fail closed, got {result:?}"
            );
        }

        #[test]
        fn selects_public_owner_when_deleting_its_test_module() {
            use super::super::changed_functions;

            let before = "pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } }\n";
            let after = "pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if !selected.all_functions_selected
                            && !selected.declarations_changed
                            && selected.deleted_orphaned_suites.is_empty()
                            && selected
                                .functions
                                .iter()
                                .map(|item| item.identity.as_str())
                                .eq(["alpha"])
                ),
                "deleting a real test module must still select its public owner, got {result:?}"
            );
        }

        #[test]
        fn selects_narrowed_private_function_when_deleting_its_test_module() {
            use super::super::changed_functions;

            let before = "pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } }\n";
            let after = "fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n";
            let expected = super::super::SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["alpha".to_owned()],
            );

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if !selected.all_functions_selected
                            && !selected.declarations_changed
                            && selected.deleted_orphaned_suites.contains(&expected)
                            && selected
                                .functions
                                .iter()
                                .map(|item| item.identity.as_str())
                                .eq(["alpha"])
                ),
                "narrowing a public function to private while deleting its test module must still select it, got {result:?}"
            );
        }

        #[test]
        fn relocates_orphaned_test_module_to_public_owner() {
            use super::super::changed_functions;

            let before = "pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn ok() {} } }\n";
            let after = "pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n#[cfg(test)] mod tests { mod alpha { #[test] fn ok() {} } }\n";
            let expected = super::super::SuiteKey::new(
                Vec::new(),
                "tests".to_owned(),
                vec!["orphan".to_owned()],
            );

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Ok(selected)
                        if !selected.all_functions_selected
                            && !selected.declarations_changed
                            && selected.deleted_orphaned_suites.contains(&expected)
                            && selected
                                .functions
                                .iter()
                                .map(|item| item.identity.as_str())
                                .eq(["alpha"])
                ),
                "relocating an orphaned test module to its public owner must select only that owner, got {result:?}"
            );
        }

        #[test]
        fn rejects_adding_orphaned_test_module_with_sibling_public_owner() {
            use super::super::{SelectionError, changed_functions};

            let before = "pub fn alpha() -> u8 { 1 }\n";
            let after = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn bad() {} } }\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Err(SelectionError::TestModuleNoMatchingPublicOwner {
                        candidates,
                        label,
                    }) if candidates == "alpha" && label == "tests::orphan"
                ),
                "adding an orphaned test module with sibling public owners must fail closed, got {result:?}"
            );
        }

        #[test]
        fn rejects_adding_orphaned_test_module_without_public_owners() {
            use super::super::{SelectionError, changed_functions};

            let before = "fn helper() -> u8 { 1 }\n";
            let after = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn bad() {} } }\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Err(SelectionError::TestModuleNoPublicOwner { label })
                        if label == "tests::orphan"
                ),
                "adding an orphaned test module without public owners must fail closed, got {result:?}"
            );
        }

        #[test]
        fn rejects_modifying_retained_orphaned_test_module_with_sibling_public_owner() {
            use super::super::{SelectionError, changed_functions};

            let before = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn a() {} } }\n";
            let after = "pub fn alpha() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn b() {} } }\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Err(SelectionError::TestModuleNoMatchingPublicOwner {
                        candidates,
                        label,
                    }) if candidates == "alpha" && label == "tests::orphan"
                ),
                "modifying a retained orphaned test module with sibling public owners must fail closed, got {result:?}"
            );
        }

        #[test]
        fn rejects_modifying_retained_orphaned_test_module_without_public_owners() {
            use super::super::{SelectionError, changed_functions};

            let before = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn a() {} } }\n";
            let after = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests { mod orphan { #[test] fn b() {} } }\n";

            let result = changed_functions(
                &super::super::test_support::source_path("src/lib.rs"),
                &[],
                before,
                after,
                after,
            );

            assert!(
                matches!(
                    &result,
                    Err(SelectionError::TestModuleNoPublicOwner { label })
                        if label == "tests::orphan"
                ),
                "modifying a retained orphaned test module without public owners must fail closed, got {result:?}"
            );
        }
    }

    mod is_excluded_item {
        use super::super::is_excluded_item;
        use crate::parser::parse_file;
        use verus_syn::Item;

        #[test]
        fn distinguishes_excluded_and_active_module_attributes() {
            let active = parse_file("mod active {}")
                .ok()
                .and_then(|file| file.items.into_iter().next());
            let excluded = parse_file("#[cfg(not(feature = \"x\"))] mod off {}")
                .ok()
                .and_then(|file| file.items.into_iter().next());
            assert!(matches!(active, Some(Item::Mod(module)) if !is_excluded_item(&module.attrs)));
            assert!(matches!(excluded, Some(Item::Mod(module)) if is_excluded_item(&module.attrs)));
        }
    }

    /// Formatting, source preservation, and `{:#}` chain rendering for `SelectionError`.
    mod selection_error {
        mod source_read {
            use crate::selection::SelectionError;
            use std::io;

            #[test]
            fn wraps_snapshot_error_preserving_display_and_downcast() {
                let err = SelectionError::source_read(io::Error::other("blob unreadable"));
                assert_eq!(err.to_string(), "blob unreadable");
                assert!(matches!(
                    err,
                    SelectionError::SourceRead(inner)
                        if inner.downcast_ref::<io::Error>().is_some()
                ));
            }
        }

        use super::super::{ParseError, SelectionError};
        use core::error::Error as _;
        use proc_macro2::Span;
        use std::{io, path::PathBuf};

        #[test]
        fn formats_nested_file_context_and_hints_without_duplication() {
            let nested = SelectionError::FileContext {
                path: PathBuf::from("src/lib.rs"),
                source: Box::new(SelectionError::from(ParseError::Syntax {
                    column: 8,
                    line: 1,
                    ordinary: syn::Error::new(Span::call_site(), "expected fn"),
                    verus: verus_syn::Error::new(Span::call_site(), "unexpected eof"),
                })),
            };
            assert_eq!(nested.to_string(), "src/lib.rs");
            assert!(nested.source().is_some());
            let chain = crate::format_error_chain(&nested);
            assert_eq!(
                chain,
                "src/lib.rs: source parse failed at 1:8 (ordinary Rust: expected fn): unexpected eof"
            );
            assert_eq!(chain.matches("unexpected eof").count(), 1);
            assert_eq!(chain.matches("expected fn").count(), 1);

            let unknown = SelectionError::UnknownProductionFunction {
                available: String::from("alpha, beta"),
                identity: String::from("missing"),
                path: PathBuf::from("src/lib.rs"),
            };
            assert_eq!(
                unknown.to_string(),
                "no production function missing in src/lib.rs (available: alpha, beta)"
            );

            let orphan = SelectionError::TestModuleNoMatchingPublicOwner {
                candidates: String::from("alpha, beta"),
                label: String::from("tests::wrong"),
            };
            assert_eq!(
                orphan.to_string(),
                "changed test module tests::wrong has no public owner (public owners in module: alpha, beta)"
            );

            let read_err = SelectionError::source_read(io::Error::other("missing blob"));
            assert_eq!(read_err.to_string(), "missing blob");
            assert!(matches!(
                read_err,
                SelectionError::SourceRead(inner)
                    if inner.downcast_ref::<io::Error>().is_some()
            ));
        }
    }

    mod external_shorthand_table {
        #![expect(
            clippy::expect_used,
            reason = "fixture workspace files and targets must initialize cleanly"
        )]
        use super::super::alloc::collections::BTreeSet;
        use super::super::{
            ExternalShorthand, InventoryCompleteness, SelectionError, TestPrefix,
            external_shorthand_table, source_targets_at, test_support::source_path,
        };
        use crate::workspace::{
            PackageName, TargetKey, TargetKind, TargetName, WorkspaceError,
            all_production_targets_at,
        };
        use serde_json::json;
        use std::fs;
        use std::path::Path;

        #[test]
        fn records_shorthand_and_canonical_collisions_within_same_module() {
            let dir = tempfile::tempdir().expect("tempdir");
            let canonical_root = dir.path().canonicalize().expect("canonical root");
            let root = canonical_root.as_path();
            fs::create_dir_all(root.join("src")).expect("mkdir src");
            fs::write(root.join("src/lib.rs"), "pub mod a;\npub fn unique() {}\n")
                .expect("write lib");
            fs::write(
                root.join("src/a.rs"),
                concat!(
                    "pub struct S; impl S { pub fn collide() {} }\n",
                    "pub mod s { pub fn collide() {} }\n",
                    "pub struct HTTP2Reply; impl HTTP2Reply { pub fn send() {} }\n",
                    "pub struct Http2Reply; impl Http2Reply { pub fn send() {} }\n",
                    "pub fn solo_u() {}\n",
                    "pub struct Tests; impl Tests { pub fn solo_u() {} }\n",
                    "pub fn solo_p() {}\n",
                    "pub struct Proptests; impl Proptests { pub fn solo_p() {} }\n",
                    "struct PrivOnly; impl PrivOnly { fn hidden() {} }\n",
                    "mod priv_only { fn hidden() {} }\n",
                ),
            )
            .expect("write a");

            let project = json!({
                "workspace_root": root,
                "workspace_members": ["demo"],
                "packages": [{
                    "id": "demo",
                    "name": "demo",
                    "manifest_path": root.join("Cargo.toml"),
                    "targets": [{ "name": "demo", "kind": ["lib"], "src_path": root.join("src/lib.rs") }]
                }]
            });
            let read_ws = |rel: &Path| Ok(fs::read(root.join(rel)).ok());
            let mut targets = source_targets_at(root, Path::new("src/lib.rs"), &project, &read_ws)
                .expect("lib target");
            targets.extend(
                source_targets_at(root, Path::new("src/a.rs"), &project, &read_ws)
                    .expect("a target"),
            );

            let selected = BTreeSet::from([source_path("src/lib.rs")]);
            let read_sel = |rel: &Path| Ok(fs::read(root.join(rel)).ok());
            let table =
                external_shorthand_table(root, &targets, &selected, &read_sel).expect("table");
            let key = TargetKey::new(
                PackageName::try_new(String::from("demo")).expect("pkg"),
                TargetKind::Lib,
                TargetName::try_new(String::from("demo")).expect("name"),
            );
            let entry = table.get(&key).expect("demo target entry");
            let sh = |segs: &[&str]| ExternalShorthand::from_segments(segs).expect("shorthand");
            let px = |raw: &str| TestPrefix::try_new(raw.to_owned()).expect("prefix");
            assert_eq!(entry.completeness, InventoryCompleteness::Complete);
            assert_eq!(
                entry.unit,
                BTreeSet::from([
                    sh(&["a", "http2_reply", "send"]),
                    sh(&["a", "s", "collide"]),
                    sh(&["a", "tests", "solo_u"]),
                ])
            );
            assert_eq!(
                entry.property,
                BTreeSet::from([
                    sh(&["a", "http2_reply", "send"]),
                    sh(&["a", "proptests", "solo_p"]),
                    sh(&["a", "s", "collide"]),
                ])
            );
            assert_eq!(
                entry.ambiguous_canonicals,
                BTreeSet::from([
                    px("a::proptests::http2_reply::send::"),
                    px("a::tests::http2_reply::send::"),
                ])
            );
        }

        #[test]
        fn skips_external_test_targets_foreign_roots_and_proc_macros() {
            let dir = tempfile::tempdir().expect("tempdir");
            let canonical_root = dir.path().canonicalize().expect("canonical root");
            let root = canonical_root.as_path();
            let foreign_dir = tempfile::tempdir().expect("foreign dir");
            let foreign_root = foreign_dir.path().canonicalize().expect("foreign root");
            fs::create_dir_all(root.join("src")).expect("mkdir src");
            fs::create_dir_all(foreign_root.join("src")).expect("mkdir foreign src");
            fs::write(
                root.join("src/lib.rs"),
                "#[proc_macro] pub fn macro_fn() {}\npub struct Tests; impl Tests { pub fn macro_fn() {} }\n#[cfg(test)] mod tests;\n",
            )
            .expect("write lib");
            fs::write(
                root.join("src/tests.rs"),
                "mod ok { #[test] fn pass() {} }\n",
            )
            .expect("write tests");
            fs::write(foreign_root.join("src/lib.rs"), "pub fn foreign() {}\n")
                .expect("write foreign");

            let project = json!({
                "workspace_root": root,
                "workspace_members": ["demo"],
                "packages": [{
                    "id": "demo",
                    "name": "demo",
                    "manifest_path": root.join("Cargo.toml"),
                    "targets": [{ "name": "demo", "kind": ["lib"], "src_path": root.join("src/lib.rs") }]
                }]
            });
            let foreign_project = json!({
                "workspace_root": &foreign_root,
                "workspace_members": ["foreign"],
                "packages": [{
                    "id": "foreign",
                    "name": "foreign",
                    "manifest_path": foreign_root.join("Cargo.toml"),
                    "targets": [{ "name": "foreign", "kind": ["lib"], "src_path": foreign_root.join("src/lib.rs") }]
                }]
            });
            let read_ws = |rel: &Path| Ok(fs::read(root.join(rel)).ok());
            let read_foreign = |rel: &Path| Ok(fs::read(foreign_root.join(rel)).ok());
            let mut targets = source_targets_at(root, Path::new("src/lib.rs"), &project, &read_ws)
                .expect("lib target");
            targets.extend(
                source_targets_at(root, Path::new("src/tests.rs"), &project, &read_ws)
                    .expect("tests target"),
            );
            targets.extend(
                source_targets_at(
                    &foreign_root,
                    Path::new("src/lib.rs"),
                    &foreign_project,
                    &read_foreign,
                )
                .expect("foreign target"),
            );
            let read_sel = |rel: &Path| Ok(fs::read(root.join(rel)).ok());
            let table =
                external_shorthand_table(root, &targets, &BTreeSet::new(), &read_sel).expect("ok");
            let key = TargetKey::new(
                PackageName::try_new(String::from("demo")).expect("pkg"),
                TargetKind::Lib,
                TargetName::try_new(String::from("demo")).expect("name"),
            );
            let entry = table.get(&key).expect("demo entry");
            assert_eq!(entry.completeness, InventoryCompleteness::Complete);
            assert_eq!(entry.unit, BTreeSet::new());
            assert_eq!(entry.property, BTreeSet::new());
            assert_eq!(entry.ambiguous_canonicals, BTreeSet::new());
            assert_eq!(table.len(), 1);
        }

        #[test]
        fn marks_unselected_parse_errors_incomplete() {
            let dir = tempfile::tempdir().expect("tempdir");
            let canonical_root = dir.path().canonicalize().expect("canonical root");
            let root = canonical_root.as_path();
            fs::create_dir_all(root.join("src")).expect("mkdir src");
            fs::write(root.join("src/lib.rs"), "pub mod b;\npub fn unique() {}\n")
                .expect("write lib");
            fs::write(root.join("src/b.rs"), "pub fn ok() {}\n").expect("write b");

            let project = json!({
                "workspace_root": root,
                "workspace_members": ["demo"],
                "packages": [{
                    "id": "demo",
                    "name": "demo",
                    "manifest_path": root.join("Cargo.toml"),
                    "targets": [{
                        "name": "demo",
                        "kind": ["lib"],
                        "src_path": root.join("src/lib.rs"),
                    }]
                }]
            });
            let read_ws = |rel: &Path| Ok(fs::read(root.join(rel)).ok());
            let mut targets = source_targets_at(root, Path::new("src/lib.rs"), &project, &read_ws)
                .expect("lib target");
            targets.extend(
                source_targets_at(root, Path::new("src/b.rs"), &project, &read_ws)
                    .expect("b target"),
            );

            fs::write(root.join("src/b.rs"), "pub fn broken(").expect("break b");
            let read_sel = |rel: &Path| Ok(fs::read(root.join(rel)).ok());
            let selected_lib = BTreeSet::from([source_path("src/lib.rs")]);
            let incomplete_table =
                external_shorthand_table(root, &targets, &selected_lib, &read_sel)
                    .expect("unselected parse error marks incomplete");
            let key = TargetKey::new(
                PackageName::try_new(String::from("demo")).expect("pkg"),
                TargetKind::Lib,
                TargetName::try_new(String::from("demo")).expect("name"),
            );
            let expected_completeness = InventoryCompleteness::IncompleteModules {
                first: vec![String::from("b")],
                rest: Vec::new(),
            };
            let entry = incomplete_table.get(&key).expect("entry");
            assert_eq!(entry.completeness, expected_completeness);
            assert_eq!(entry.unit, BTreeSet::new());
            assert_eq!(entry.property, BTreeSet::new());
            assert_eq!(entry.ambiguous_canonicals, BTreeSet::new());

            let only_broken_targets = targets
                .into_iter()
                .filter(|target| target.source().file() == root.join("src/b.rs"))
                .collect::<Vec<_>>();
            let only_incomplete =
                external_shorthand_table(root, &only_broken_targets, &selected_lib, &read_sel)
                    .expect("sole unselected unparseable target marks incomplete");
            let solo_entry = only_incomplete.get(&key).expect("sole target entry");
            assert_eq!(solo_entry.completeness, expected_completeness);
            assert_eq!(solo_entry.unit, BTreeSet::new());
            assert_eq!(solo_entry.property, BTreeSet::new());
            assert_eq!(solo_entry.ambiguous_canonicals, BTreeSet::new());
        }

        #[test]
        fn propagates_selected_parse_errors() {
            let dir = tempfile::tempdir().expect("tempdir");
            let canonical_root = dir.path().canonicalize().expect("canonical root");
            let root = canonical_root.as_path();
            fs::create_dir_all(root.join("src")).expect("mkdir src");
            fs::write(root.join("src/lib.rs"), "pub mod b;\npub fn unique() {}\n")
                .expect("write lib");
            fs::write(root.join("src/b.rs"), "pub fn ok() {}\n").expect("write b");

            let project = json!({
                "workspace_root": root,
                "workspace_members": ["demo"],
                "packages": [{
                    "id": "demo",
                    "name": "demo",
                    "manifest_path": root.join("Cargo.toml"),
                    "targets": [{
                        "name": "demo",
                        "kind": ["lib"],
                        "src_path": root.join("src/lib.rs"),
                    }]
                }]
            });
            let read_ws = |rel: &Path| Ok(fs::read(root.join(rel)).ok());
            let mut targets = source_targets_at(root, Path::new("src/lib.rs"), &project, &read_ws)
                .expect("lib target");
            targets.extend(
                source_targets_at(root, Path::new("src/b.rs"), &project, &read_ws)
                    .expect("b target"),
            );

            fs::write(root.join("src/b.rs"), "pub fn broken(").expect("break b");
            let read_sel = |rel: &Path| Ok(fs::read(root.join(rel)).ok());
            let selected_broken = BTreeSet::from([source_path("src/b.rs")]);
            let err = external_shorthand_table(root, &targets, &selected_broken, &read_sel)
                .expect_err("selected parse error must fail");
            assert!(matches!(err, SelectionError::Parse(_)));
        }

        #[test]
        fn marks_unselected_invalid_source_path_target_incomplete() {
            let root = Path::new("/captured");
            let bad_rel = Path::new(r"src/bad\name.rs");
            let metadata = json!({
                "workspace_members": ["p"],
                "packages": [{
                    "id": "p",
                    "name": "p",
                    "targets": [
                        {"name": "p", "kind": ["lib"], "src_path": root.join("src/lib.rs")},
                        {"name": "helper", "kind": ["bin"], "src_path": root.join(bad_rel)}
                    ]
                }]
            });
            let read_ws = |file: &Path| {
                if file == Path::new("src/lib.rs") {
                    Ok(Some(b"pub fn alpha() -> u8 { 1 }\n".to_vec()))
                } else {
                    Ok(Some(b"fn main() {}\n".to_vec()))
                }
            };
            let targets = all_production_targets_at(root, &metadata, &|file| {
                read_ws(file).map_err(WorkspaceError::source_read)
            })
            .expect("production targets");
            let selected = BTreeSet::from([source_path("src/lib.rs")]);

            let table = external_shorthand_table(root, &targets, &selected, &read_ws)
                .expect("unselected invalid path must not abort");

            let bad_target = targets
                .iter()
                .find(|target| target.name.as_inner() == "helper")
                .expect("helper target");
            let collisions = table
                .get(&bad_target.key())
                .expect("incomplete helper entry");
            assert_eq!(
                collisions.completeness,
                InventoryCompleteness::from_modules(vec![Vec::new()])
            );
        }

        #[test]
        fn propagates_non_path_capture_errors() {
            use std::os::unix::fs::symlink;

            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().join("loop_root");
            let metadata = json!({
                "workspace_members": ["p"],
                "packages": [{
                    "id": "p",
                    "name": "p",
                    "targets": [
                        {"name": "p", "kind": ["lib"], "src_path": root.join("src/lib.rs")}
                    ]
                }]
            });
            let read_ws = |_file: &Path| Ok(Some(b"pub fn alpha() -> u8 { 1 }\n".to_vec()));
            let targets = all_production_targets_at(&root, &metadata, &|file| {
                read_ws(file).map_err(WorkspaceError::source_read)
            })
            .expect("production targets");
            symlink(&root, &root).expect("create self-referencing symlink");

            let err = external_shorthand_table(&root, &targets, &BTreeSet::new(), &read_ws)
                .expect_err("non-path canonicalization error must propagate");

            assert!(matches!(err, SelectionError::Io(_)));
        }
    }
}

#[cfg(test)]
mod proptests {
    mod all_functions_in_source {
        #![expect(
            clippy::expect_used,
            reason = "generated valid Rust names must resolve cleanly"
        )]
        use super::super::{all_functions_in_source, source_targets_at, test_support::cases};
        use crate::workspace::WorkspaceError;
        use proptest::{prop_assert, prop_assert_eq};
        use serde_json::json;
        use std::path::Path;

        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn selects_generated_public_and_private_owners(
                pub_name in "pub_[a-z]{1,6}",
                priv_name in "priv_[a-z]{1,6}",
            ) {
                let root = Path::new("/all_fns_prop");
                let file = Path::new("src/lib.rs");
                let test_file = Path::new("src/tests.rs");
                let source = format!(
                    "#[proc_macro] pub fn shim() {{}}\nfn main() {{}}\npub fn {pub_name}() -> u8 {{ {priv_name}() }}\nfn {priv_name}() -> u8 {{ 1 }}\nmod sub {{ pub fn entry() {{}} fn main() {{}} }}\n#[cfg(test)] mod tests;\n"
                );
                let tests = format!("mod {pub_name} {{ #[test] fn ok() {{}} }}\n");
                let read = |path: &Path| {
                    Ok(if path == file {
                        Some(source.as_bytes().to_vec())
                    } else if path == test_file {
                        Some(tests.as_bytes().to_vec())
                    } else {
                        None
                    })
                };
                let metadata = json!({
                    "workspace_members": ["pkg"],
                    "packages": [{
                        "id": "pkg",
                        "name": "pkg",
                        "manifest_path": root.join("Cargo.toml"),
                        "targets": [{"name": "pkg", "kind": ["lib"], "src_path": root.join(file)}]
                    }]
                });
                let read_ws = |path: &Path| {
                    read(path)
                        .map_err(WorkspaceError::source_read)
                };
                let prod_targets =
                    source_targets_at(root, file, &metadata, &read_ws).expect("prod");
                let test_targets =
                    source_targets_at(root, test_file, &metadata, &read_ws).expect("tests");
                let prod = prod_targets.first().expect("one prod");
                let test_target = test_targets.first().expect("one test");
                let selected = all_functions_in_source(root, file, prod, &read).expect("selected");
                let mut names: Vec<&str> = selected
                    .iter()
                    .map(|item| item.identity.as_inner().as_str())
                    .collect();
                names.sort_unstable();
                let mut expected = vec![pub_name.as_str(), priv_name.as_str(), "sub::entry", "sub::main"];
                expected.sort_unstable();
                prop_assert_eq!(names, expected);
                prop_assert!(all_functions_in_source(root, test_file, test_target, &read).is_err());
                prop_assert!(all_functions_in_source(root, test_file, prod, &read).is_err());
                prop_assert!(all_functions_in_source(root, Path::new("../outside.rs"), prod, &read).is_err());
                let bad_read = |_path: &Path| Ok(Some(b"fn broken( {".to_vec()));
                prop_assert!(all_functions_in_source(root, file, prod, &bad_read).is_err());
            }
        }
    }

    mod introduced_nominals {
        use super::super::{BTreeSet, introduced_nominals, test_support::cases};
        use proptest::{prop_assert, prop_assert_eq};

        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn reports_generated_new_nominal_names(suffix in "[A-Z][a-z]{1,8}") {
                let added = format!("Added{suffix}");
                let before = "struct Existing;";
                let after = format!("{before} struct {added};");
                let renamed = format!("struct Renamed{suffix};");
                prop_assert_eq!(introduced_nominals(before, before).ok(), Some(BTreeSet::new()));
                prop_assert_eq!(introduced_nominals(before, &after).ok(), Some(BTreeSet::from([added])));
                prop_assert!(introduced_nominals(before, &renamed).is_err());
            }
        }
    }

    mod named_function {
        use crate::selection::test_support::{cases, named};
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn scopes_each_qualified_name(name in "owner_[a-z]{1,6}") { named(&name); }
        }
    }

    mod same_nominal_names {
        use super::super::{same_nominal_names, test_support::cases};
        use proptest::prop_assert_eq;

        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn compares_generated_bindings(suffix in "[A-Z][a-z]{1,8}") {
                let selected = format!("struct Selected{suffix};");
                let same = format!("struct Selected{suffix} {{ value: u8 }}");
                let different = format!("struct Working{suffix};");
                prop_assert_eq!(same_nominal_names(&selected, &same).ok(), Some(true));
                prop_assert_eq!(same_nominal_names(&selected, &different).ok(), Some(false));
            }
        }
    }

    mod select_source {
        use crate::selection::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn selects_the_named_owner_at_each_snapshot(name in "item_[a-z]{1,8}") {
                super::super::test_support::historical_source(&name);
            }
        }
    }

    mod resolve_edit_at {
        use crate::selection::test_support::cases;
        proptest::proptest! { #![proptest_config(cases())] #[test] fn checks_each_captured_owner(name in "item_[a-z]{1,7}") { super::super::test_support::captured_edit(&name); } }
    }

    mod resolve_edit {
        use crate::selection::test_support::cases;
        proptest::proptest! {
        #![proptest_config(cases())] #[test] fn bounds_each_policy_edit_within_one_function(name in "item_[a-z]{1,6}"){ super::super::test_support::policy_edits(&name); } }
    }

    /// Owner, namespace and span properties across generated edits.
    mod changed_functions {
        use super::super::{
            BadFunctionIdentity, BadPrefixPath, FunctionIdentityError, SelectionError,
            TestPrefixError, changed_functions,
        };
        use crate::selection::test_support::cases;
        use proptest::{prop_assert, prop_oneof, strategy::Just};
        proptest::proptest! {
                #![proptest_config(cases())]
            #[test]
            fn preserves_qualified_identity(
                left in "alpha_[a-z]{0,6}", right in "zeta_[a-z]{0,6}", value in u16::MIN..u16::MAX
            ) {
                super::super::test_support::check_selection(&left, &right, value, value.wrapping_add(1));

                let before = format!("pub fn {left}() -> u8 {{ 1 }}");
                let after = format!("pub fn {left}() -> u8 {{ 2 }}");
                let padded_mod = format!(" {right}");
                let expected_bad_id = format!("{padded_mod}::{left}");
                let bad_id_rejected = matches!(
                    changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[padded_mod], &before, &after, &after),
                    Err(SelectionError::InvalidFunctionIdentity {
                        identity,
                        source: FunctionIdentityError::ValidFunctionIdentity(BadFunctionIdentity),
                    }) if identity == expected_bad_id
                );
                prop_assert!(bad_id_rejected);

                let embedded_mod = format!("{right}::nested");
                let expected_bad_prefix_id = format!("{embedded_mod}::{left}");
                let bad_prefix_rejected = matches!(
                    changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[embedded_mod], &before, &after, &after),
                    Err(SelectionError::InvalidTestPrefix {
                        identity,
                        source: TestPrefixError::ValidPrefixPath(BadPrefixPath::InvalidSegment),
                    }) if identity == expected_bad_prefix_id
                );
                prop_assert!(bad_prefix_rejected);
            }
        }

        proptest::proptest! {
            #![proptest_config(cases())]

            #[test]
            fn rejects_generated_unparseable_before_revision(owner in "owner_[a-z]{1,6}") {
                use super::super::{SelectionError, changed_functions};
                use proptest::prop_assert;

                let valid = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let invalid = format!("pub fn {owner}( {{");

                let result =
                    changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &invalid, &valid, &valid);

                prop_assert!(
                    matches!(&result, Err(SelectionError::Parse(_))),
                    "invalid before source must fail to parse, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_unparseable_after_revision(owner in "owner_[a-z]{1,6}") {
                use super::super::{SelectionError, changed_functions};
                use proptest::prop_assert;

                let valid = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let invalid = format!("pub fn {owner}( {{");

                let result =
                    changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &valid, &invalid, &valid);

                prop_assert!(
                    matches!(&result, Err(SelectionError::Parse(_))),
                    "invalid after source must fail to parse, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_unparseable_working_revision(owner in "owner_[a-z]{1,6}") {
                use super::super::{SelectionError, changed_functions};
                use proptest::prop_assert;

                let valid = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let invalid = format!("pub fn {owner}( {{");

                let result =
                    changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &valid, &valid, &invalid);

                prop_assert!(
                    matches!(&result, Err(SelectionError::Parse(_))),
                    "invalid working source must fail to parse, got {result:?}"
                );
            }

            #[test]
            fn widens_deleted_private_helper_only_to_generated_public_owners(
                owner in "owner_[a-z]{1,6}",
                keep in "keep_[a-z]{1,6}",
                gone in "gone_[a-z]{1,6}",
            ) {
                use super::super::changed_functions;
                use proptest::prop_assert;

                let after = format!("pub fn {owner}() -> u8 {{ 1 }}\nfn {keep}() -> u8 {{ 2 }}\n");
                let before = format!("{after}fn {gone}() -> u8 {{ 3 }}\n");

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Ok(selected)
                            if !selected.all_functions_selected
                                && !selected.declarations_changed
                                && selected
                                    .functions
                                    .iter()
                                    .map(|item| item.identity.as_str())
                                    .eq([owner.as_str()])
                    ),
                    "expected only public owner {owner}, got {result:?}"
                );
            }

            #[test]
            fn allows_deleting_generated_orphaned_test_modules_with_sibling_public_owner(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::changed_functions;
                use proptest::prop_assert;

                let other_suite = if suite == "tests" { "proptests" } else { "tests" };
                let shared = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod {other_suite} {{ mod {owner} {{ #[test] fn alt() {{}} }} }}\nmod inner {{ pub fn sibling() -> u8 {{ 2 }} #[cfg(test)] mod {suite} {{ mod sibling {{ #[test] fn ok() {{}} }} }} }}\n"
                );
                let before = format!(
                    "{shared}#[cfg(test)] mod {suite} {{ mod {owner} {{ #[test] fn ok() {{}} }} mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!(
                    "{shared}#[cfg(test)] mod {suite} {{ mod {owner} {{ #[test] fn ok() {{}} }} }}\n"
                );
                let expected = super::super::SuiteKey::new(Vec::new(), suite.to_owned(), vec![orphan]);

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Ok(selected)
                            if !selected.all_functions_selected
                                && !selected.declarations_changed
                                && selected.deleted_orphaned_suites.len() == 1
                                && selected.deleted_orphaned_suites.contains(&expected)
                                && selected.functions.is_empty()
                    ),
                    "expected empty selection on orphan delete, got {result:?}"
                );
            }

            #[test]
            fn allows_deleting_generated_orphaned_test_modules_without_public_owners(
                helper in "helper_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::changed_functions;
                use proptest::prop_assert;

                let after = format!("fn {helper}() -> u8 {{ 1 }}\n");
                let before = format!(
                    "{after}#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let expected = super::super::SuiteKey::new(Vec::new(), suite.to_owned(), vec![orphan]);

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Ok(selected)
                            if !selected.all_functions_selected
                                && !selected.declarations_changed
                                && selected.deleted_orphaned_suites.len() == 1
                                && selected.deleted_orphaned_suites.contains(&expected)
                                && selected.functions.is_empty()
                    ),
                    "expected empty selection on orphan delete without public owners, got {result:?}"
                );
            }

            #[test]
            fn allows_deleting_generated_sole_orphan_leaving_empty_container_with_public_owner(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::changed_functions;
                use proptest::prop_assert;

                let root_suite = format!(
                    "pub fn root_fn() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ mod root_fn {{ #[test] fn ok() {{}} }} }}\n"
                );
                let before = format!(
                    "{root_suite}mod inner {{ pub fn {owner}() -> u8 {{ 2 }} #[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn stale() {{}} }} }} }}\n"
                );
                let after = format!(
                    "{root_suite}mod inner {{ pub fn {owner}() -> u8 {{ 2 }} #[cfg(test)] mod {suite} {{}} }}\n"
                );
                let expected = super::super::SuiteKey::new(vec!["inner".to_owned()], suite.to_owned(), vec![orphan]);

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Ok(selected)
                            if !selected.all_functions_selected
                                && !selected.declarations_changed
                                && selected.deleted_orphaned_suites.len() == 1
                                && selected.deleted_orphaned_suites.contains(&expected)
                                && selected.functions.is_empty()
                    ),
                    "expected empty selection when leaving empty container, got {result:?}"
                );
            }

            #[test]
            fn selects_generated_public_owner_when_deleting_direct_root_test_container(
                owner in "owner_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::changed_functions;
                use proptest::prop_assert;

                let before = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ #[test] fn direct() {{}} }}\n"
                );
                let after = format!("pub fn {owner}() -> u8 {{ 1 }}\n");

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Ok(selected)
                            if selected.all_functions_selected
                                && selected.deleted_orphaned_suites.is_empty()
                                && selected
                                    .functions
                                    .iter()
                                    .map(|item| item.identity.as_str())
                                    .eq([owner.as_str()])
                    ),
                    "expected public owner selection when deleting direct root tests, got {result:?}"
                );
            }

            #[test]
            fn allows_deleting_generated_sole_orphan_leaving_empty_container_without_public_owners(
                helper in "helper_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::changed_functions;
                use proptest::prop_assert;

                let before = format!(
                    "fn {helper}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!("fn {helper}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{}}\n");
                let expected = super::super::SuiteKey::new(Vec::new(), suite.to_owned(), vec![orphan]);

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Ok(selected)
                            if !selected.all_functions_selected
                                && !selected.declarations_changed
                                && selected.deleted_orphaned_suites.len() == 1
                                && selected.deleted_orphaned_suites.contains(&expected)
                                && selected.functions.is_empty()
                    ),
                    "expected empty selection when leaving empty container without public owners, got {result:?}"
                );
            }

            #[test]
            fn selects_generated_public_owner_when_emptying_direct_root_tests(
                owner in "owner_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::changed_functions;
                use proptest::prop_assert;

                let before = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ #[test] fn direct() {{}} }}\n"
                );
                let after = format!("pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{}}\n");

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Ok(selected)
                            if selected.all_functions_selected
                                && selected.deleted_orphaned_suites.is_empty()
                                && selected
                                    .functions
                                    .iter()
                                    .map(|item| item.identity.as_str())
                                    .eq([owner.as_str()])
                    ),
                    "expected public owner selection when emptying direct root tests, got {result:?}"
                );
            }

            #[test]
            fn selects_generated_public_owner_when_adding_direct_item_to_emptied_container(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::changed_functions;
                use proptest::prop_assert;

                let before = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ const X: u8 = 1; }}\n"
                );
                let expected = super::super::SuiteKey::new(Vec::new(), suite.to_owned(), vec![orphan]);

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Ok(selected)
                            if selected.all_functions_selected
                                && selected.deleted_orphaned_suites.contains(&expected)
                                && selected
                                    .functions
                                    .iter()
                                    .map(|item| item.identity.as_str())
                                    .eq([owner.as_str()])
                    ),
                    "expected owner selection when adding direct item, got {result:?}"
                );
            }

            #[test]
            fn selects_generated_public_owner_when_changing_emptied_container_header(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::changed_functions;
                use proptest::prop_assert;

                let before = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] #[allow(dead_code)] mod {suite} {{}}\n"
                );
                let expected = super::super::SuiteKey::new(Vec::new(), suite.to_owned(), vec![orphan]);

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Ok(selected)
                            if selected.all_functions_selected
                                && selected.deleted_orphaned_suites.contains(&expected)
                                && selected
                                    .functions
                                    .iter()
                                    .map(|item| item.identity.as_str())
                                    .eq([owner.as_str()])
                    ),
                    "expected owner selection when changing emptied container header, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_empty_root_container_with_different_suite_class(
                helper in "helper_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                old_suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::{SelectionError, changed_functions};
                use proptest::prop_assert;

                let new_suite = if old_suite == "tests" {
                    "proptests"
                } else {
                    "tests"
                };
                let before = format!(
                    "fn {helper}() -> u8 {{ 1 }}\n#[cfg(test)] mod {old_suite} {{ mod {orphan} {{ #[test] fn stale() {{}} }} }}\n"
                );
                let after = format!("fn {helper}() -> u8 {{ 1 }}\n#[cfg(test)] mod {new_suite} {{}}\n");

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Err(SelectionError::TestModuleNoPublicOwner { label }) if label == new_suite
                    ),
                    "expected rejection when replacing empty root container with different suite class, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_emptied_retained_orphan_container_with_sibling_owner(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                child in "child_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::{SelectionError, changed_functions};
                use proptest::prop_assert;

                let before = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn stale() {{}} mod {child} {{ #[test] fn nested() {{}} }} }} }}\n"
                );
                let after = format!(
                    "pub fn {owner}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ mod {orphan} {{ mod {child} {{ #[test] fn nested() {{}} }} }} }}\n"
                );
                let expected_label = format!("{suite}::{orphan}");

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Err(SelectionError::TestModuleNoMatchingPublicOwner {
                            candidates,
                            label,
                        }) if candidates == &owner && label == &expected_label
                    ),
                    "expected TestModuleNoMatchingPublicOwner on retained orphan container, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_emptied_retained_orphan_container_without_public_owners(
                helper in "helper_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                child in "child_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::{SelectionError, changed_functions};
                use proptest::prop_assert;

                let before = format!(
                    "fn {helper}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn stale() {{}} mod {child} {{ #[test] fn nested() {{}} }} }} }}\n"
                );
                let after = format!(
                    "fn {helper}() -> u8 {{ 1 }}\n#[cfg(test)] mod {suite} {{ mod {orphan} {{ mod {child} {{ #[test] fn nested() {{}} }} }} }}\n"
                );
                let expected_label = format!("{suite}::{orphan}");

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Err(SelectionError::TestModuleNoPublicOwner { label })
                            if label == &expected_label
                    ),
                    "expected TestModuleNoPublicOwner on retained orphan container, got {result:?}"
                );
            }

            #[test]
            fn selects_generated_public_owner_when_deleting_its_test_module(
                owner in "owner_[a-z]{1,6}",
                other in "other_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::changed_functions;
                use proptest::prop_assert;

                let after = format!("pub fn {owner}() -> u8 {{ 1 }}\npub fn {other}() -> u8 {{ 2 }}\n");
                let before = format!(
                    "{after}#[cfg(test)] mod {suite} {{ mod {owner} {{ #[test] fn ok() {{}} }} }}\n"
                );

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Ok(selected)
                            if !selected.all_functions_selected
                                && !selected.declarations_changed
                                && selected.deleted_orphaned_suites.is_empty()
                                && selected
                                    .functions
                                    .iter()
                                    .map(|item| item.identity.as_str())
                                    .eq([owner.as_str()])
                    ),
                    "expected owner {owner} when deleting its test module, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_added_orphan_with_sibling_public_owner(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::{SelectionError, changed_functions};
                use proptest::prop_assert;

                let before = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let after = format!(
                    "{before}#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn bad() {{}} }} }}\n"
                );
                let expected_label = format!("{suite}::{orphan}");

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Err(SelectionError::TestModuleNoMatchingPublicOwner {
                            candidates,
                            label,
                        }) if candidates == &owner && label == &expected_label
                    ),
                    "expected TestModuleNoMatchingPublicOwner, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_modified_orphan_with_sibling_public_owner(
                owner in "owner_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::{SelectionError, changed_functions};
                use proptest::prop_assert;

                let base = format!("pub fn {owner}() -> u8 {{ 1 }}\n");
                let before = format!(
                    "{base}#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn a() {{}} }} }}\n"
                );
                let after = format!(
                    "{base}#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn b() {{}} }} }}\n"
                );
                let expected_label = format!("{suite}::{orphan}");

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Err(SelectionError::TestModuleNoMatchingPublicOwner {
                            candidates,
                            label,
                        }) if candidates == &owner && label == &expected_label
                    ),
                    "expected TestModuleNoMatchingPublicOwner, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_added_orphan_without_public_owners(
                helper in "helper_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::{SelectionError, changed_functions};
                use proptest::prop_assert;

                let before = format!("fn {helper}() -> u8 {{ 1 }}\n");
                let after = format!(
                    "{before}#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn bad() {{}} }} }}\n"
                );
                let expected_label = format!("{suite}::{orphan}");

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Err(SelectionError::TestModuleNoPublicOwner { label })
                            if label == &expected_label
                    ),
                    "expected TestModuleNoPublicOwner, got {result:?}"
                );
            }

            #[test]
            fn rejects_generated_modified_orphan_without_public_owners(
                helper in "helper_[a-z]{1,6}",
                orphan in "orphan_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                use super::super::{SelectionError, changed_functions};
                use proptest::prop_assert;

                let base = format!("fn {helper}() -> u8 {{ 1 }}\n");
                let before = format!(
                    "{base}#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn a() {{}} }} }}\n"
                );
                let after = format!(
                    "{base}#[cfg(test)] mod {suite} {{ mod {orphan} {{ #[test] fn b() {{}} }} }}\n"
                );
                let expected_label = format!("{suite}::{orphan}");

                let result = changed_functions(&super::super::test_support::source_path("src/lib.rs"), &[], &before, &after, &after);

                prop_assert!(
                    matches!(
                        &result,
                        Err(SelectionError::TestModuleNoPublicOwner { label })
                            if label == &expected_label
                    ),
                    "expected TestModuleNoPublicOwner, got {result:?}"
                );
            }
        }
    }

    mod is_excluded_item {
        use super::super::{is_excluded_item, test_support::cases};
        use crate::parser::parse_file;
        use proptest::prop_assert;
        use verus_syn::Item;

        proptest::proptest! {
            #![proptest_config(cases())]

            #[test]
            fn forwards_exclusion_classification_for_generated_modules(
                name in "item_[a-z]{1,6}",
                feature in "feat_[a-z]{1,6}",
            ) {
                let active = format!("mod {name} {{}}");
                let gated = format!("#[cfg(not(feature = \"{feature}\"))] mod {name} {{}}");
                let active_excluded = parse_file(&active)
                    .ok()
                    .and_then(|file| file.items.into_iter().next())
                    .is_some_and(|item| matches!(item, Item::Mod(module) if is_excluded_item(&module.attrs)));
                let gated_excluded = parse_file(&gated)
                    .ok()
                    .and_then(|file| file.items.into_iter().next())
                    .is_some_and(|item| matches!(item, Item::Mod(module) if is_excluded_item(&module.attrs)));
                prop_assert!(!active_excluded);
                prop_assert!(gated_excluded);
            }
        }
    }

    mod selection_error {
        mod source_read {
            use crate::selection::{SelectionError, test_support::cases};
            use proptest::prelude::*;
            use std::io;

            proptest! {
                #![proptest_config(cases())]
                #[test]
                fn preserves_arbitrary_error_messages(message in "[a-z0-9 _:-]{1,32}") {
                    let err = SelectionError::source_read(io::Error::other(message.clone()));
                    prop_assert_eq!(err.to_string(), message);
                    prop_assert!(matches!(
                        err,
                        SelectionError::SourceRead(inner)
                            if inner.downcast_ref::<io::Error>().is_some()
                    ));
                }
            }
        }
    }

    mod external_shorthand_table {
        #![expect(
            clippy::expect_used,
            reason = "generated valid Rust identifiers form clean temporary target fixtures"
        )]
        use super::super::alloc::collections::BTreeSet;
        use super::super::{
            ExternalShorthand, InventoryCompleteness, SelectionError, TestPrefix,
            external_shorthand_table, source_targets_at,
            test_support::{cases, source_path},
        };
        use crate::workspace::{
            PackageName, TargetKey, TargetKind, TargetName, WorkspaceError,
            all_production_targets_at,
        };
        use proptest::prelude::*;
        use serde_json::json;
        use std::fs;
        use std::path::{Path, PathBuf};

        proptest! {
            #![proptest_config(cases())]
            #[test]
            fn detects_same_module_shorthand_collisions_and_unselected_parse_incompleteness(
                func in "fn_[a-z]{1,6}",
                broken_mod in "mod_[a-z]{1,6}",
            ) {
                let dir = tempfile::tempdir().expect("tempdir");
                let canonical_root = dir.path().canonicalize().expect("canonical root");
                let root = canonical_root.as_path();
                let foreign_dir = tempfile::tempdir().expect("foreign dir");
                let foreign_root = foreign_dir.path().canonicalize().expect("foreign root");
                fs::create_dir_all(root.join("src")).expect("mkdir");
                fs::create_dir_all(foreign_root.join("src")).expect("mkdir foreign");
                let lib_src = format!(
                    concat!(
                        "pub mod {broken_mod};\n",
                        "pub fn unique_{func}() {{}}\n",
                        "#[proc_macro] pub fn macro_{func}() {{}}\n",
                        "#[cfg(test)] mod tests;\n",
                        "pub struct Owner;\n",
                        "impl Owner {{ pub fn {func}() {{}} }}\n",
                        "pub mod owner {{ pub fn {func}() {{}} }}\n",
                        "pub struct HTTP2Reply;\n",
                        "impl HTTP2Reply {{ pub fn {func}() {{}} }}\n",
                        "pub struct Http2Reply;\n",
                        "impl Http2Reply {{ pub fn {func}() {{}} }}\n",
                        "pub fn u_{func}() {{}}\n",
                        "pub struct Tests;\n",
                        "impl Tests {{ pub fn u_{func}() {{}} pub fn macro_{func}() {{}} }}\n",
                        "pub fn p_{func}() {{}}\n",
                        "pub struct Proptests;\n",
                        "impl Proptests {{ pub fn p_{func}() {{}} }}\n",
                        "struct PrivOnly;\n",
                        "impl PrivOnly {{ fn {func}() {{}} }}\n",
                        "mod priv_only {{ fn {func}() {{}} }}\n",
                    ),
                    broken_mod = broken_mod,
                    func = func,
                );
                fs::write(root.join("src/lib.rs"), lib_src).expect("write lib");
                fs::write(root.join("src/tests.rs"), "mod ok { #[test] fn pass() {} }\n")
                    .expect("write tests");
                fs::write(root.join(format!("src/{broken_mod}.rs")), "pub fn ok() {}\n")
                    .expect("write mod");
                fs::write(foreign_root.join("src/lib.rs"), "pub fn foreign() {}\n")
                    .expect("write foreign");
                let project = json!({
                    "workspace_root": root,
                    "workspace_members": ["demo"],
                    "packages": [{
                        "id": "demo",
                        "name": "demo",
                        "manifest_path": root.join("Cargo.toml"),
                        "targets": [{
                            "name": "demo",
                            "kind": ["lib"],
                            "src_path": root.join("src/lib.rs"),
                        }]
                    }]
                });
                let foreign_project = json!({
                    "workspace_root": &foreign_root,
                    "workspace_members": ["foreign"],
                    "packages": [{
                        "id": "foreign",
                        "name": "foreign",
                        "manifest_path": foreign_root.join("Cargo.toml"),
                        "targets": [{
                            "name": "foreign",
                            "kind": ["lib"],
                            "src_path": foreign_root.join("src/lib.rs"),
                        }]
                    }]
                });
                let read_ws = |rel: &Path| Ok(fs::read(root.join(rel)).ok());
                let read_foreign = |rel: &Path| Ok(fs::read(foreign_root.join(rel)).ok());
                let mut targets =
                    source_targets_at(root, Path::new("src/lib.rs"), &project, &read_ws)
                        .expect("lib target");
                targets.extend(
                    source_targets_at(root, Path::new("src/tests.rs"), &project, &read_ws)
                        .expect("tests target"),
                );
                let mod_rel = PathBuf::from(format!("src/{broken_mod}.rs"));
                targets.extend(
                    source_targets_at(root, &mod_rel, &project, &read_ws).expect("mod target"),
                );
                targets.extend(
                    source_targets_at(
                        &foreign_root,
                        Path::new("src/lib.rs"),
                        &foreign_project,
                        &read_foreign,
                    )
                    .expect("foreign target"),
                );

                let selected = BTreeSet::from([source_path("src/lib.rs")]);
                let read_sel = |rel: &Path| Ok(fs::read(root.join(rel)).ok());
                let clean = external_shorthand_table(root, &targets, &selected, &read_sel)
                    .expect("clean table");
                let key = TargetKey::new(
                    PackageName::try_new(String::from("demo")).expect("pkg"),
                    TargetKind::Lib,
                    TargetName::try_new(String::from("demo")).expect("name"),
                );
                let sh = |segs: &[&str]| ExternalShorthand::from_segments(segs).expect("shorthand");
                let px = |raw: String| TestPrefix::try_new(raw).expect("prefix");
                let clean_entry = clean.get(&key).expect("target entry");
                let expected_unit = BTreeSet::from([
                    sh(&["http2_reply", func.as_str()]),
                    sh(&["owner", func.as_str()]),
                    sh(&["tests", &format!("u_{func}")]),
                ]);
                let expected_property = BTreeSet::from([
                    sh(&["http2_reply", func.as_str()]),
                    sh(&["owner", func.as_str()]),
                    sh(&["proptests", &format!("p_{func}")]),
                ]);
                let expected_ambiguous = BTreeSet::from([
                    px(format!("proptests::http2_reply::{func}::")),
                    px(format!("tests::http2_reply::{func}::")),
                ]);
                prop_assert_eq!(&clean_entry.completeness, &InventoryCompleteness::Complete);
                prop_assert_eq!(&clean_entry.unit, &expected_unit);
                prop_assert_eq!(&clean_entry.property, &expected_property);
                prop_assert_eq!(&clean_entry.ambiguous_canonicals, &expected_ambiguous);

                fs::write(root.join(&mod_rel), "pub fn broken(").expect("corrupt mod");
                let incomplete = external_shorthand_table(root, &targets, &selected, &read_sel)
                    .expect("incomplete table");
                let expected_completeness = InventoryCompleteness::IncompleteModules {
                    first: vec![broken_mod.clone()],
                    rest: Vec::new(),
                };
                let inc_entry = incomplete.get(&key).expect("target entry");
                prop_assert_eq!(&inc_entry.completeness, &expected_completeness);
                prop_assert_eq!(&inc_entry.unit, &expected_unit);
                prop_assert_eq!(&inc_entry.property, &expected_property);
                prop_assert_eq!(&inc_entry.ambiguous_canonicals, &expected_ambiguous);

                let only_broken: Vec<_> = targets
                    .iter()
                    .filter(|target| target.source().file() == root.join(&mod_rel))
                    .cloned()
                    .collect();
                let solo_incomplete =
                    external_shorthand_table(root, &only_broken, &selected, &read_sel)
                        .expect("sole unselected unparseable target marks incomplete");
                let solo_entry = solo_incomplete.get(&key).expect("sole target entry");
                prop_assert_eq!(&solo_entry.completeness, &expected_completeness);
                prop_assert_eq!(&solo_entry.unit, &BTreeSet::new());
                prop_assert_eq!(&solo_entry.property, &BTreeSet::new());
                prop_assert_eq!(&solo_entry.ambiguous_canonicals, &BTreeSet::new());

                let selected_broken =
                    BTreeSet::from([source_path(&format!("src/{broken_mod}.rs"))]);
                let err = external_shorthand_table(root, &targets, &selected_broken, &read_sel)
                    .expect_err("selected parse failure propagates");
                let is_parse = matches!(err, SelectionError::Parse(_));
                prop_assert!(is_parse);
            }

            #[test]
            fn marks_generated_unselected_invalid_source_paths_incomplete(
                prefix in "[a-z]{1,5}",
                suffix in "[a-z]{1,5}",
            ) {
                let root = Path::new("/captured");
                let bad_rel = format!("src/{prefix}\\{suffix}.rs");
                let metadata = json!({
                    "workspace_members": ["p"],
                    "packages": [{
                        "id": "p",
                        "name": "p",
                        "targets": [
                            {"name": "p", "kind": ["lib"], "src_path": root.join("src/lib.rs")},
                            {"name": "helper", "kind": ["bin"], "src_path": root.join(&bad_rel)}
                        ]
                    }]
                });
                let read_ws = |file: &Path| {
                    if file == Path::new("src/lib.rs") {
                        Ok(Some(b"pub fn alpha() -> u8 { 1 }\n".to_vec()))
                    } else {
                        Ok(Some(b"fn main() {}\n".to_vec()))
                    }
                };
                let targets = all_production_targets_at(root, &metadata, &|file| {
                    read_ws(file).map_err(WorkspaceError::source_read)
                })
                .expect("production targets");
                let selected = BTreeSet::from([source_path("src/lib.rs")]);

                let table = external_shorthand_table(root, &targets, &selected, &read_ws)
                    .expect("unselected invalid source path must not abort");

                let bad_target = targets
                    .iter()
                    .find(|target| target.name.as_inner() == "helper")
                    .expect("helper target");
                let collisions = table
                    .get(&bad_target.key())
                    .expect("incomplete helper entry");
                prop_assert_eq!(
                    &collisions.completeness,
                    &InventoryCompleteness::from_modules(vec![Vec::new()])
                );
            }

            #[test]
            fn propagates_generated_non_path_capture_errors(stem in "[a-z]{2,8}") {
                use std::os::unix::fs::symlink;

                let dir = tempfile::tempdir().expect("tempdir");
                let root = dir.path().join(format!("loop_{stem}"));
                let metadata = json!({
                    "workspace_members": ["p"],
                    "packages": [{
                        "id": "p",
                        "name": "p",
                        "targets": [
                            {"name": "p", "kind": ["lib"], "src_path": root.join("src/lib.rs")}
                        ]
                    }]
                });
                let read_ws = |_file: &Path| Ok(Some(b"pub fn alpha() -> u8 { 1 }\n".to_vec()));
                let targets = all_production_targets_at(&root, &metadata, &|file| {
                    read_ws(file).map_err(WorkspaceError::source_read)
                })
                .expect("production targets");
                symlink(&root, &root).expect("create self-referencing symlink");

                let err = external_shorthand_table(&root, &targets, &BTreeSet::new(), &read_ws)
                    .expect_err("non-path canonicalization error must propagate");

                prop_assert!(matches!(err, SelectionError::Io(_)));
            }
        }
    }
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "fixture failures should identify the broken discovery expectation"
    )]
    #![expect(
        clippy::assertions_on_result_states,
        reason = "these scenarios assert rejection or acceptance of input"
    )]
    use super::changed_functions;
    use crate::workspace::{SourcePath, WorkspaceError};
    use proptest::test_runner::{Config, FileFailurePersistence};
    use std::path::Path;

    /// Construct a valid fixture [`SourcePath`] from a canonical workspace-relative literal.
    pub(super) fn source_path(path: &str) -> SourcePath {
        SourcePath::try_new(path.to_owned()).expect("valid fixture source path")
    }

    /// Keep replay seeds under the checkout's declared regression output.
    pub(super) fn cases() -> Config {
        Config {
            cases: 8,
            failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                "proptest-regressions/lib.txt",
            ))),
            ..Config::default()
        }
    }

    /// Extract raw prefix strings from a list of validated test prefixes.
    fn prefix_strings(prefixes: Vec<super::TestPrefix>) -> Vec<String> {
        prefixes
            .into_iter()
            .map(super::TestPrefix::into_inner)
            .collect()
    }

    /// Resolve a production identity from a snapshot that differs from the live editor.
    pub(super) fn named(name: &str) {
        use super::named_function;
        use crate::selection::source_targets;
        use serde_json::json;
        use std::fs;
        let temp = tempfile::tempdir().expect("fixture workspace");
        let root = temp.path().canonicalize().expect("physical package");
        let file = Path::new("lib.rs");
        let tests = Path::new("tests.rs");
        let source = format!("pub fn {name}(){{}} fn helper(){{}} #[cfg(test)] mod tests;");
        fs::write(root.join(file), "pub fn old(){} #[cfg(test)] mod tests;").expect("live source");
        fs::write(root.join(tests), "fn internal(){}").expect("external tests");
        let metadata = json!({"workspace_members":["p"],"packages":[{"id":"p","name":"p","manifest_path":root.join("Cargo.toml"),"targets":[{"name":"p","kind":["lib"],"src_path":root.join(file)}]}]});
        let targets = source_targets(&root, file, &metadata).expect("source");
        let target = targets.first().expect("production target");
        let read = |path: &Path| {
            Ok(if path == file {
                Some(source.as_bytes().to_vec())
            } else if path == tests {
                Some(b"fn internal(){}".to_vec())
            } else {
                None
            })
        };
        let lookup = |identity| named_function(&root, file, target, identity, &read);
        assert_eq!(
            named_function(&root, Path::new("./lib.rs"), target, name, &read)
                .expect("normalized relative path")
                .file
                .as_path(),
            file
        );
        for identity in [name, "helper"] {
            let selected = lookup(identity).expect("captured function");
            assert_eq!(selected.identity.as_inner(), &identity);
            assert_eq!(
                prefix_strings(selected.suites.unit_prefixes()),
                [format!("tests::{name}::")]
            );
            assert_eq!(
                prefix_strings(selected.suites.property_prefixes()),
                [format!("proptests::{name}::")]
            );
            assert!(
                source
                    .get(selected.span.range())
                    .expect("captured span")
                    .contains(identity)
            );
        }
        assert!(lookup("old").is_err());
        let private_suite = |path: &Path| {
            if path == tests {
                Ok(Some(b"mod helper { #[test] fn boundary() {} }".to_vec()))
            } else {
                read(path)
            }
        };
        let direct = named_function(&root, file, target, "helper", &private_suite)
            .expect_err("private helpers belong to the public suite");
        assert!(matches!(
            direct,
            super::SelectionError::PrivateDirectTestModule { identity } if identity == "helper"
        ));
        assert!(named_function(&root, tests, target, name, &read).is_err());
        let test_targets = source_targets(&root, tests, &metadata).expect("external module");
        let test_target = test_targets.first().expect("test target");
        let rejected = named_function(&root, tests, test_target, "internal", &read)
            .expect_err("test fixture owner");
        assert!(matches!(
            rejected,
            super::SelectionError::ExpectedProductionSource { path } if path == tests
        ));

        // Use the physical child file and the same qualified method spelling as the CLI.
        let child = Path::new("parser.rs");
        fs::write(root.join(file), "pub mod parser;").expect("module declaration");
        let method = format!("pub struct Parser; impl Parser {{pub fn {name}(){{}}}}");
        fs::write(root.join(child), &method).expect("external production module");
        let children = source_targets(&root, child, &metadata).expect("child target");
        let parser = children.first().expect("one child module");
        let identity = format!("parser::Parser::{name}");
        let method_source = |path: &Path| Ok((path == child).then(|| method.as_bytes().to_vec()));
        let selected = named_function(&root, child, parser, &identity, &method_source)
            .expect("qualified method in child");
        assert_eq!(selected.identity.as_inner(), &identity);
        assert_eq!(
            prefix_strings(selected.suites.unit_prefixes()),
            [format!("parser::tests::parser::{name}::")]
        );
        fs::remove_file(root.join(child)).expect("remove live child to test snapshot-only lookup");
        assert_eq!(
            named_function(&root, child, parser, &identity, &method_source)
                .expect("snapshot-only named function on existing root")
                .identity
                .as_inner(),
            &identity
        );

        named_generics_and_hints(&root, child, parser, name);
    }

    /// Verify balanced generic omission, `->` function arrows, partial omission, literals,
    /// `{...}` const-generic blocks, and fail-closed rejection.
    fn assert_generic_matching() {
        use super::{is_balanced_angles, matches_with_omitted_generics, normalize_identity};

        for valid in [
            "Foo<fn() -> u8>::get",
            "<fn(A) -> B as Tr<X>>::go",
            "Tag<u8,{1<2}>::read",
            "Tag<u8,{\"a{\".len()}>::read",
            "Tag<u8,{\"\\\"{\".len()}>::read",
            "Tag<u8,{\"a\\\"<b\".len()}>::read",
            "Tag<u8,{'{'}>::read",
            "Tag<'<'>::read",
            "Tag<u8,{'<'}>::read",
            "Tag<u8,{'\\''}>::read",
            "Tag<u8,{'\\x3c'}>::read",
            "Foo<'a,T>::get",
        ] {
            assert!(is_balanced_angles(&normalize_identity(valid)), "{valid}");
        }
        for invalid in [
            "Policy<oops",
            "<Fifo as Ranker::rank",
            "Policy<R>>",
            "Policy<R<S>::check",
            "Tag<u8,{1>::read",
            "Tag<u8,1}>::read",
            "Tag<u8,{\"a>::read",
            "Tag<u8,{'\\n>::read",
        ] {
            assert!(!is_balanced_angles(invalid), "{invalid}");
        }
        for (candidate, query) in [
            ("Foo<fn() -> u8>::get", "Foo::get"),
            ("<fn(A) -> B as Tr<X>>::go", "<fn(A) -> B as Tr>::go"),
            (
                "<Map<T> as core::ops::Index<()>>::index",
                "<Map as core::ops::Index<()>>::index",
            ),
            ("Outer<Inner<T>>::call", "Outer::call"),
            ("Box<T>", "Box"),
            ("Type_<T>::get", "Type_::get"),
            ("Foo<'a,T>::get", "Foo::get"),
            ("Tag<u8,{\"a\\\"<b>\".len()}>::read", "Tag::read"),
            ("Tag<u8,{\"a{\".len()}>::read", "Tag::read"),
            ("Tag<u8,{1<2}>::read", "Tag::read"),
            ("Tag<u8,{1<2}>::read", "Tag<u8,{1<2}>::read"),
            ("Tag<'<'>::read", "Tag::read"),
            ("Tag<u8,{'{'}>::read", "Tag::read"),
            ("Tag<u8,{'<'}>::read", "Tag::read"),
            ("Tag<u8,{'\\''}>::read", "Tag::read"),
            ("Tag<u8,{'\\x3c'}>::read", "Tag::read"),
            ("Tag<u8,{1}>::Outer<T>::read", "Tag<u8,{1}>::Outer::read"),
        ] {
            assert!(
                matches_with_omitted_generics(
                    &normalize_identity(candidate),
                    &normalize_identity(query),
                ),
                "{candidate} vs {query}"
            );
        }
        for (candidate, query) in [
            (
                "Tag<u8,{\"a<b>\".len()}>::read",
                "Tag<u8,{\"a\".len()}>::read",
            ),
            (
                "Tag<u8,{\"a\".len()}>::read",
                "Tag<u8,{\"a<b>\".len()}>::read",
            ),
            ("Tag<\"a<b>\">::read", "Tag<\"a\">::read"),
            ("Tag<u8,{a<b>}>::read", "Tag<u8,{a}>::read"),
            ("Tag<u8,{'<'}>::read", "Tag<u8,{'>'}>::read"),
            ("Tag<u8,{\"a\"}>::read", "Tag<u8,{1}>::read"),
            ("a\"b\"<T>", "a\"b\""),
            ("Tag<u8,{1>::read", "Tag::read"),
            ("Tag<u8,1}>::read", "Tag::read"),
            ("Tag<u8,{\"a>::read", "Tag::read"),
            (
                "<Map<T> as core::ops::Index<()>>::index",
                "<Map<T> as core::ops::Index<u8>>::index",
            ),
            ("<Foo<R> as Tr<X>>::go", "<Foo<R> as Tr<Wrong>>::go"),
            ("<fn(A) -> B as Tr<X>>::go", "<fn(A) -> B as Tr<Wrong>>::go"),
            ("Policy<R>::check", "Policy<Wrong>::check"),
            ("beta", "beta<oops"),
            ("beta<oops", "beta<oops"),
            ("alpha_extra", "alpha"),
            ("module::<Foo as Bar>::go", "module::go"),
            ("Policy<R>::check", "Policy<R>>"),
            ("Policy<R>::check", "Policy<R>::check::extra"),
            ("Policy<oops", "Policy"),
        ] {
            assert!(
                !matches_with_omitted_generics(
                    &normalize_identity(candidate),
                    &normalize_identity(query),
                ),
                "{candidate} vs {query}"
            );
        }
    }

    /// Verify partial generic omission, function-pointer arrows, and fail-closed rejection via `named_function`.
    fn assert_generic_queries(
        root: &Path,
        child: &Path,
        parser: &super::Target,
        name: &str,
        compact: &str,
        generic_source: &impl Fn(&Path) -> Result<Option<Vec<u8>>, super::SelectionError>,
    ) {
        use super::named_function;

        assert_eq!(
            named_function(
                root,
                child,
                parser,
                "parser::<Map as core::ops::Index<()>>::index",
                generic_source,
            )
            .expect("partial generic omission resolves unambiguously")
            .name,
            "index"
        );
        assert_eq!(
            named_function(
                root,
                child,
                parser,
                "parser::<Policy as Tr<u8>>::go",
                generic_source,
            )
            .expect("partial generic omission on trait impl resolves unambiguously")
            .name,
            "go"
        );
        for malformed in [
            format!("parser::Policy::{name}<oops"),
            format!("parser::Policy<R>::{name}>"),
            format!("parser::Policy<R<S>::{name}"),
            format!("parser::Policy<Wrong>::{name}"),
            String::from("parser::<Fifo as Ranker::rank"),
            String::from("parser::<Policy<R> as Tr<Wrong>>::go"),
            String::from("parser::<Map as core::ops::Index<u8>>::index"),
        ] {
            let rejected = named_function(root, child, parser, &malformed, generic_source)
                .expect_err("malformed or mismatched generic query must fail closed");
            assert!(matches!(
                rejected,
                super::SelectionError::UnknownProductionFunction {
                    available,
                    identity: found_identity,
                    path,
                } if found_identity == malformed && path == child && available.contains(compact)
            ));
        }
        assert_generic_matching();
    }

    /// Exercise generic-query normalization, unknown-function hints, and mismatched test-module hints.
    fn named_generics_and_hints(root: &Path, child: &Path, parser: &super::Target, name: &str) {
        use super::named_function;
        // Generic impls match regardless of whitespace around angle brackets and accept unambiguous omitted generics.
        let generic_source_text = format!(
            "pub struct Policy<R>(core::marker::PhantomData<R>); \
             impl<R> Policy<R> {{ pub fn {name}(&self) -> usize {{ 1 }} }} \
             pub struct Map<T>(core::marker::PhantomData<T>); \
             impl<T> core::ops::Index<()> for Map<T> {{ type Output = (); fn index(&self, (): ()) -> &() {{ &() }} }} \
             pub trait Tr<X> {{ fn go(&self); }} \
             impl<R> Tr<u8> for Policy<R> {{ fn go(&self) {{}} }} \
             pub trait Ranker {{ fn rank(&self); }} \
             pub struct Fifo; \
             impl Ranker for Fifo {{ fn rank(&self) {{}} }}"
        );
        let generic_source =
            |path: &Path| Ok((path == child).then(|| generic_source_text.as_bytes().to_vec()));
        let compact = format!("parser::Policy<R>::{name}");
        let omitted = format!("parser::Policy::{name}");
        let spaced = format!("parser::Policy < R >::{name}");
        for query in [&compact, &omitted, &spaced] {
            let resolved = named_function(root, child, parser, query, &generic_source)
                .expect("normalized generic query");
            assert_eq!(resolved.name, name);
        }
        let trait_resolved = named_function(
            root,
            child,
            parser,
            "parser::<Fifo as Ranker>::rank",
            &generic_source,
        )
        .expect("normalized trait impl query");
        assert_eq!(trait_resolved.name, "rank");
        assert_eq!(
            super::normalize_identity(
                "plan_runner::platform::<PlanDirLockGuard < '_ > as Drop>::drop"
            ),
            "plan_runner::platform::<PlanDirLockGuard<'_> as Drop>::drop"
        );
        assert_eq!(
            super::normalize_identity(
                "serde::<[T ; N] as DeserializeLabeled < 'de >>::deserialize"
            ),
            "serde::<[T;N] as DeserializeLabeled<'de>>::deserialize"
        );
        assert_eq!(
            super::normalize_identity("serde::<(A , B) as ::core::fmt::Display>::fmt"),
            "serde::<(A,B) as ::core::fmt::Display>::fmt"
        );
        let missing = named_function(root, child, parser, "parser::missing", &generic_source)
            .expect_err("unknown function reports available candidates");
        assert!(matches!(
            missing,
            super::SelectionError::UnknownProductionFunction {
                available,
                identity: found_identity,
                path,
            } if found_identity == "parser::missing"
                && path == child
                && available.contains(&compact)
                && available.contains("parser::<Fifo as Ranker>::rank")
        ));
        assert_generic_queries(root, child, parser, name, &compact, &generic_source);

        // A changed test module with no matching owner lists candidate public owners in that module.
        let before_mod = "pub fn expected_owner() -> u8 { 1 }\n#[cfg(test)] mod tests { mod wrong_name { #[test] fn a() {} } }\n";
        let after_mod = "pub fn expected_owner() -> u8 { 1 }\n#[cfg(test)] mod tests { mod wrong_name { #[test] fn b() {} } }\n";
        let orphan_suite = super::select_source(
            root,
            child,
            parser,
            &|path| Ok((path == child).then(|| before_mod.as_bytes().to_vec())),
            &|path| Ok((path == child).then(|| after_mod.as_bytes().to_vec())),
            &|path| Ok((path == child).then(|| after_mod.as_bytes().to_vec())),
        )
        .expect_err("mismatched test module reports public owner hints");
        assert!(matches!(
            orphan_suite,
            super::SelectionError::TestModuleNoMatchingPublicOwner { candidates, label }
                if label.contains("wrong_name") && candidates.contains("expected_owner")
        ));
    }

    /// Exercise real policy-owner boundaries and historical suite changes against the same target.
    pub(super) fn policy_edits(name: &str) {
        use super::resolve_edit;
        use crate::selection::source_targets;
        use serde_json::json;
        use std::fs;
        let temporary = tempfile::tempdir().expect("test package");
        let root = temporary.path();
        fs::create_dir_all(root.join("src")).expect("package directory");
        let source = format!(
            "pub fn {name}() {{}} pub fn other() {{}} fn helper(){{}} #[cfg(test)] mod tests;"
        );
        let file = Path::new("src/lib.rs");
        fs::write(root.join(file), &source).expect("source");
        let test_file = Path::new("src/tests.rs");
        let tests =
            format!("mod {name}{{#[test]fn case(){{let _=1;}}}} mod other{{#[test]fn case(){{}}}}");
        fs::write(root.join(test_file), &tests).expect("tests");
        let metadata = json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","manifest_path":root.join("Cargo.toml"),"targets":[{"name":"pkg","kind":["lib"],"src_path":root.join(file)}]}]});
        let production_targets = source_targets(root, file, &metadata).expect("declared source");
        let test_targets = source_targets(root, test_file, &metadata).expect("test owners");
        let prod = production_targets.first().expect("one production target");
        let test = test_targets.first().expect("one test target");
        let location = source.find(name).expect("function identifier");
        let end = location.checked_add(name.len()).expect("bounded fixture");
        let edit_span = crate::EditSpan::new(location, end).expect("nonempty edit span");
        let function = resolve_edit(root, file, prod, &source, edit_span).expect("contained edit");
        assert_eq!(function.name, name);
        fs::create_dir_all(root.join("src/nested")).expect("alternate spelling");
        fs::write(root.join(file), "pub fn later() {}").expect("later working source");
        for alternate in [
            root.join(file),
            "src/nested/../lib.rs".into(),
            "./src/lib.rs".into(),
        ] {
            let owner = resolve_edit(root, &alternate, prod, &source, edit_span)
                .expect("original supplied source");
            assert_eq!(owner, function);
        }
        assert!(crate::EditSpan::new(location, location).is_none());
        let oob = crate::EditSpan::new(source.len(), usize::MAX).expect("out-of-bounds edit span");
        let cross = crate::EditSpan::new(location, source.len()).expect("cross-function edit span");
        let test_span = crate::EditSpan::new(1, 4).expect("nonempty test span");
        assert!(resolve_edit(root, file, prod, &source, oob).is_err());
        assert!(resolve_edit(root, file, prod, &source, cross).is_err());
        assert!(resolve_edit(root, test_file, prod, &source, edit_span).is_err());
        assert!(resolve_edit(root, test_file, test, &tests, test_span).is_err());
        let fixture = format!("pub fn {name}() -> bool {{ true }}");
        fs::write(root.join(test_file), &fixture).expect("external fixture helper");
        let offset = fixture.find("true").expect("fixture expression");
        let fixture_end = offset.checked_add(4).expect("bounded fixture expression");
        let fixture_span =
            crate::EditSpan::new(offset, fixture_end).expect("nonempty fixture edit span");
        assert!(matches!(
            resolve_edit(root, test_file, test, &fixture, fixture_span)
                .expect_err("a test fixture helper cannot own an equivalent policy"),
            super::SelectionError::InvalidEditSpan {
                end: found_end,
                path,
                start: found_start,
            } if path.as_path() == test_file && found_start == offset && found_end == fixture_end
        ));
        assert!(resolve_edit(root, Path::new("../outside.rs"), prod, &source, edit_span).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let alias = Path::new("src/alias.rs");
            symlink(root.join(file), root.join(alias)).expect("source symlink");
            assert!(resolve_edit(root, alias, prod, &source, edit_span).is_err());
        }
    }

    /// Changing a live helper suite cannot redirect a captured policy edit.
    pub(super) fn captured_edit(name: &str) {
        use super::resolve_edit_at;
        use crate::selection::source_targets_at;
        use serde_json::json;
        let root = Path::new("/captured");
        let path = Path::new("src/lib.rs");
        let module = format!("pub fn {name}(){{}} fn helper(){{}} #[cfg(test)] mod tests;");
        let tests = "mod helper{}";
        let read = |file: &Path| {
            Ok(if file == path {
                Some(module.as_bytes().to_vec())
            } else if file == Path::new("src/tests.rs") {
                Some(tests.as_bytes().to_vec())
            } else {
                None
            })
        };
        let metadata = json!({"workspace_members":["p"],"packages":[{"id":"p","name":"p","targets":[{"name":"p","kind":["lib"],"src_path":root.join(path)}]}]});
        let read_ws = |file: &Path| read(file).map_err(WorkspaceError::source_read);
        let targets = source_targets_at(root, path, &metadata, &read_ws).expect("captured graph");
        let target = targets.first().expect("owner");
        let body = module.find(name).expect("public function");
        let end = body.checked_add(name.len()).expect("bounded public name");
        let public_span = crate::EditSpan::new(body, end).expect("nonempty public edit span");
        let test_file = Path::new("src/tests.rs");
        let test_targets =
            source_targets_at(root, test_file, &metadata, &read_ws).expect("test graph");
        let test_target = test_targets.first().expect("external test target");
        assert_eq!(
            resolve_edit_at(root, path, target, &module, public_span, &read)
                .expect("captured public owner")
                .name,
            name
        );
        assert_eq!(
            resolve_edit_at(
                root,
                Path::new("./src/lib.rs"),
                target,
                &module,
                public_span,
                &read
            )
            .expect("normalized captured path")
            .file
            .as_path(),
            path
        );
        assert!(
            resolve_edit_at(
                root,
                Path::new("src/sub/../lib.rs"),
                target,
                &module,
                public_span,
                &read
            )
            .is_err()
        );
        assert!(
            resolve_edit_at(
                Path::new("missing-relative-root"),
                path,
                target,
                &module,
                public_span,
                &read
            )
            .is_err()
        );
        assert!(crate::EditSpan::new(body, body).is_none());
        let oob = crate::EditSpan::new(body, usize::MAX).expect("out-of-bounds edit span");
        let one_two = crate::EditSpan::new(1, 2).expect("nonempty edit span");
        for (file, candidate, source, span) in [
            (path, target, module.as_str(), oob),
            (test_file, target, tests, one_two),
            (test_file, test_target, tests, one_two),
        ] {
            let expected_start = *span.start();
            let expected_end = *span.end();
            assert!(matches!(
                resolve_edit_at(root, file, candidate, source, span, &read)
                    .expect_err("invalid captured production edit"),
                super::SelectionError::InvalidEditSpan {
                    end: found_end,
                    path: found_path,
                    start: found_start,
                } if found_path.as_path() == file
                    && found_start == expected_start
                    && found_end == expected_end
            ));
        }
        let offset = module.find("helper").expect("helper");
        let span = crate::EditSpan::new(offset, offset.checked_add(1).expect("valid edit"))
            .expect("nonempty helper edit span");
        assert!(matches!(
            resolve_edit_at(root, path, target, &module, span, &read).expect_err("private owner"),
            super::SelectionError::PrivateDirectTestModule { identity } if identity == "helper"
        ));
    }

    /// Keep dependent production functions and test submodules on the same Git revision.
    pub(super) fn historical_source(name: &str) {
        use super::alloc::collections::BTreeMap;
        use super::select_source;
        use crate::selection::source_targets;
        use serde_json::json;
        use std::{fs, path::PathBuf};
        let tmp = tempfile::tempdir().expect("project");
        let root = tmp.path();
        let file = Path::new("src/lib.rs");
        let tests = Path::new("src/tests.rs");
        let sub = PathBuf::from(format!("src/tests/{name}.rs"));
        let original =
            format!("pub fn {name}()->u8{{1}} pub fn other(){{}} #[cfg(test)] mod tests;");
        let changed = original.replace("{1}", "{2}");
        let dirty = changed
            .replace("{2}", "{3}")
            .replace("pub fn other(){}", "");
        let before = BTreeMap::from([
            (file.to_owned(), original),
            (tests.to_owned(), format!("mod {name};")),
            (sub, "#[test] fn boundary(){assert!(true);}".into()),
        ]);
        let after = BTreeMap::from([
            (file.to_owned(), changed),
            (
                tests.to_owned(),
                format!("mod {name}{{#[test] fn postimage(){{}}}}"),
            ),
        ]);
        let working = BTreeMap::from([
            (file.to_owned(), dirty),
            (
                tests.to_owned(),
                format!("mod {name}{{#[test] fn uncommitted(){{}}}}"),
            ),
        ]);
        fs::create_dir_all(root.join("src")).expect("src dir");
        for (path, content) in &working {
            fs::write(root.join(path), content).expect("working file");
        }
        let metadata = json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","targets":[{"name":"pkg","kind":["lib"],"src_path":root.join(file)}]}]});
        let targets = source_targets(root, tests, &metadata).expect("test targets");
        let test = targets.first().expect("one target");
        let reader = |map: &BTreeMap<PathBuf, String>, path: &Path| {
            Ok(map.get(path).map(|source| source.as_bytes().to_vec()))
        };
        let old = |path: &Path| reader(&before, path);
        let new = |path: &Path| reader(&after, path);
        let current = |path: &Path| reader(&working, path);
        let scope =
            select_source(root, tests, test, &old, &new, &current).expect("historical scopes");
        fs::create_dir_all(root.join("src/nested")).expect("alternate path spelling");
        let alternate = select_source(
            root,
            Path::new("src/nested/../tests.rs"),
            test,
            &old,
            &new,
            &current,
        )
        .expect("same historical snapshots through an alternate spelling");
        assert_eq!(alternate.functions, scope.functions);
        assert!(!scope.all_functions_selected);
        assert_eq!(scope.functions.len(), 1);
        let owner = scope.functions.first().expect("one selected owner");
        assert_eq!(owner.name, name);
        assert_eq!(owner.file.as_path(), file);
        assert!(
            working
                .get(file)
                .expect("working owner")
                .get(owner.span.range())
                .expect("working span")
                .contains("{3}")
        );
        assert!(select_source(root, file, test, &old, &new, &current).is_err());

        let only_owner = |path: &Path| {
            if path == file {
                return Ok(before
                    .get(file)
                    .map(|text| text.replace("pub fn other(){}", "").into_bytes()));
            }
            old(path)
        };
        assert!(
            select_source(root, tests, test, &only_owner, &current, &current)
                .expect("one owner at both revisions")
                .all_functions_selected
        );
        assert!(
            !select_source(root, tests, test, &only_owner, &current, &new)
                .expect("working tree adds a second owner")
                .all_functions_selected
        );
        assert!(
            !select_source(root, tests, test, &old, &old, &old)
                .expect("empty executable selection")
                .all_functions_selected
        );
        reject_source_symlink(root, tests, test, &old);
        virtual_source(name);
    }

    /// Reject a symlinked source alias passed to `select_source`.
    #[cfg(unix)]
    fn reject_source_symlink(
        root: &Path,
        tests: &Path,
        target: &super::Target,
        read: &impl Fn(&Path) -> Result<Option<Vec<u8>>, super::SelectionError>,
    ) {
        use super::select_source;
        use std::os::unix::fs::symlink;
        let alias = Path::new("src/tests_alias.rs");
        symlink(root.join(tests), root.join(alias)).expect("test symlink");
        assert!(select_source(root, alias, target, read, read, read).is_err());
    }

    /// Non-Unix targets skip the symlink alias check.
    #[cfg(not(unix))]
    fn reject_source_symlink(
        _root: &Path,
        _tests: &Path,
        _target: &super::Target,
        _read: &impl Fn(&Path) -> Result<Option<Vec<u8>>, super::SelectionError>,
    ) {
    }

    /// Exercise `select_source` on a virtual snapshot root, including `verus!{}` external tests.
    fn virtual_source(name: &str) {
        use super::alloc::collections::BTreeMap;
        use super::select_source;
        use crate::selection::source_targets_at;
        use serde_json::json;
        use std::path::PathBuf;
        let root = Path::new("/captured");
        let file = Path::new("src/lib.rs");
        let tests = Path::new("src/tests.rs");
        let before = BTreeMap::from([
            (
                file.to_owned(),
                format!(
                    "vstd::prelude::verus! {{ pub fn {name}() -> u8 {{ 1 }} #[cfg(test)] mod tests; }}"
                ),
            ),
            (
                tests.to_owned(),
                format!("mod {name} {{ #[test] fn case() {{ let _ = 1; }} }}"),
            ),
        ]);
        let after = BTreeMap::from([
            (
                file.to_owned(),
                format!(
                    "vstd::prelude::verus! {{ pub fn {name}() -> u8 {{ 1 }} #[cfg(test)] mod tests; }}"
                ),
            ),
            (
                tests.to_owned(),
                format!("mod {name} {{ #[test] fn case() {{ let _ = 2; }} }}"),
            ),
        ]);
        let read_map = |map: &BTreeMap<PathBuf, String>, requested: &Path| {
            Ok(map.get(requested).map(|source| source.as_bytes().to_vec()))
        };
        let metadata = json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","targets":[{"name":"pkg","kind":["lib"],"src_path":root.join(file)}]}]});
        let targets = source_targets_at(root, tests, &metadata, &|requested| {
            read_map(&after, requested).map_err(WorkspaceError::source_read)
        })
        .expect("virtual verus test target");
        let target = targets.first().expect("one target");
        let selected = select_source(
            root,
            tests,
            target,
            &|requested| read_map(&before, requested),
            &|requested| read_map(&after, requested),
            &|requested| read_map(&after, requested),
        )
        .expect("virtual verus external test selection");
        assert!(!selected.declarations_changed);
        assert_eq!(selected.functions.len(), 1);
        let owner = selected.functions.first().expect("one verus owner");
        assert_eq!(owner.name, name);
        assert!(owner.verus);
        assert_eq!(owner.file.as_path(), file);
        assert!(
            after
                .get(file)
                .expect("verus source")
                .get(owner.span.range())
                .expect("verus span")
                .contains(name)
        );
        snapshot_only_live_root(name, &before, &after);
        let relative_error = select_source(
            Path::new("missing-relative-root"),
            tests,
            target,
            &|requested| read_map(&before, requested),
            &|requested| read_map(&after, requested),
            &|requested| read_map(&after, requested),
        )
        .expect_err("missing relative root must be rejected");
        assert!(matches!(
            relative_error,
            super::SelectionError::Io(_) | super::SelectionError::Workspace(_)
        ));
    }

    /// Snapshot-only files on an existing checkout root must work without live disk files.
    fn snapshot_only_live_root(
        name: &str,
        before: &super::alloc::collections::BTreeMap<super::PathBuf, String>,
        after: &super::alloc::collections::BTreeMap<super::PathBuf, String>,
    ) {
        extern crate alloc;
        use super::{PathBuf, resolve_edit_at, select_source};
        use crate::selection::source_targets_at;
        use alloc::collections::BTreeMap;
        use serde_json::json;
        use std::fs;
        let file = Path::new("src/lib.rs");
        let read_map = |map: &BTreeMap<PathBuf, String>, requested: &Path| {
            Ok(map.get(requested).map(|source| source.as_bytes().to_vec()))
        };
        let live_tmp = tempfile::tempdir().expect("live snapshot root");
        let live_root = live_tmp.path();
        let live_meta = json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","targets":[{"name":"pkg","kind":["lib"],"src_path":live_root.join(file)}]}]});
        let live_targets = source_targets_at(live_root, file, &live_meta, &|requested| {
            read_map(after, requested).map_err(WorkspaceError::source_read)
        })
        .expect("live snapshot target");
        let live_target = live_targets.first().expect("one live snapshot target");
        let live_selected = select_source(
            live_root,
            file,
            live_target,
            &|requested| read_map(before, requested),
            &|requested| read_map(after, requested),
            &|requested| read_map(after, requested),
        )
        .expect("snapshot-only file on existing root");
        assert_eq!(live_selected.functions.len(), 1);
        let live_src = after.get(file).expect("verus source");
        let start = live_src.find(name).expect("fn offset");
        let end = start.checked_add(name.len()).expect("bounded fn offset");
        let edit_span = crate::EditSpan::new(start, end).expect("nonempty edit span");
        assert_eq!(
            resolve_edit_at(live_root, file, live_target, live_src, edit_span, &|req| {
                read_map(after, req)
            })
            .expect("captured edit on live root without disk file")
            .name,
            name
        );
        let file_as_dir = live_root.join("not_a_dir");
        fs::write(&file_as_dir, "").expect("marker file");
        let non_dir_error = select_source(
            &file_as_dir.join("sub"),
            file,
            live_target,
            &|requested| read_map(before, requested),
            &|requested| read_map(after, requested),
            &|requested| read_map(after, requested),
        )
        .expect_err("non-directory root prefix must be rejected");
        assert!(matches!(
            non_dir_error,
            super::SelectionError::Io(_) | super::SelectionError::Workspace(_)
        ));
    }

    /// Identify nested suite namespaces, attributes, and public prefix overlaps.
    fn nested_owners(first: &str) {
        let compare = |before: &str, after: &str, current: &str| {
            changed_functions(&source_path("src/lib.rs"), &[], before, after, current)
        };
        let inner = format!("mod inner{{#![cfg(old)] pub fn {first}(){{}}}}");
        let new_inner = inner.replace("cfg(old)", "cfg(new)");
        assert_eq!(
            compare(&inner, &new_inner, &new_inner)
                .expect("changed inline cfg")
                .functions
                .len(),
            1
        );
        for class in ["tests", "proptests"] {
            let suite = format!(
                "pub fn {first}(){{}} #[cfg(test)] mod {class}{{mod {first}{{#![cfg(any())] #[test] fn case(){{}}}}}}"
            );
            let active = suite.replace("#![cfg(any())]", "");
            assert_eq!(
                compare(&suite, &active, &active)
                    .expect("enabled suite")
                    .functions
                    .len(),
                1
            );
            let namespace = format!(
                "struct Foo; impl Foo{{pub fn {first}(){{}}}} fn foo()->u8{{1}} #[cfg(test)] mod {class}{{mod foo{{mod {first}{{#[test]fn case(){{}}}}}}}}"
            );
            let edited = namespace.replace("{1}", "{2}");
            let result = compare(&namespace, &edited, &edited)
                .expect("namespace has no direct private test");
            assert_eq!(
                result
                    .functions
                    .first()
                    .expect("one private helper")
                    .suites
                    .unit_prefixes()
                    .into_iter()
                    .map(super::TestPrefix::into_inner)
                    .collect::<Vec<_>>(),
                [format!("tests::foo::{first}::")]
            );
        }
        let overlap = format!("pub fn foo()->u8{{1}} struct Foo; impl Foo{{pub fn {first}(){{}}}}");
        let overlapping_edit = overlap.replace("{1}", "{2}");
        assert!(matches!(
            compare(&overlap, &overlapping_edit, &overlapping_edit)
                .expect_err("test prefix collision"),
            super::SelectionError::AmbiguousTestOwner { identity }
                if identity == "foo" || identity == format!("Foo::{first}")
        ));
        let fixtures = format!(
            "pub fn {first}(){{}} #[cfg(test)] mod test_support{{mod nested{{pub fn fixture()->u8{{1}}}}}}"
        );
        let edited = fixtures.replace("{1}", "{2}");
        let suites = compare(&fixtures, &edited, &edited).expect("shared fixture scope");
        assert_eq!(
            suites
                .functions
                .first()
                .expect("fixture owner")
                .identity
                .as_inner(),
            first
        );
    }

    /// Exercise private helper renames, dead-helper deletions, and sole-function deletions.
    fn private_helper_lifecycle(baseline: &str, old: u16) {
        let compare = |before: &str, after: &str, current: &str| {
            changed_functions(&source_path("src/input.rs"), &[], before, after, current)
        };
        let renamed = baseline.replace("fn helper()", "fn helper_renamed()");
        let renamed_scope =
            compare(baseline, &renamed, &renamed).expect("private helper rename is selectable");
        assert_eq!(renamed_scope.functions.len(), 1);
        assert_eq!(
            renamed_scope
                .functions
                .first()
                .expect("renamed private helper")
                .identity
                .as_inner(),
            "inner::helper_renamed"
        );
        let removed = baseline.replace(&format!("fn helper()->u16{{{old}}}"), "");
        let removed_scope = compare(baseline, &removed, &removed)
            .expect("dead private helper removal widens to module public owners");
        assert_eq!(removed_scope.functions.len(), 2);
        let private_only = format!("fn helper()->u16{{{old}}}");
        assert!(matches!(
            compare(&private_only, "", "")
                .expect_err("deleting sole private function has no executable postimage"),
            super::SelectionError::DeletedFunction { identity } if identity == "helper"
        ));
    }

    /// Check the expected scope, target and types of edits for independent generated names.
    pub(super) fn check_selection(first: &str, second: &str, old: u16, new: u16) {
        let code = |value, helper, variant: &str| {
            format!(
            "mod inner {{ pub fn {first}() -> u16 {{ {value} }} pub(crate) fn {second}() {{}} fn helper()->u16{{{helper}}} pub enum State {{{variant}}} }}
             mod other {{ pub fn {first}() {{}} }}"
        )
        };
        let baseline = code(old, old, "A");
        let changed = code(new, old, "A");
        let working = format!("// a fresh offset for 🍒\n{changed}");
        let compare = |before: &str, after: &str, current: &str| {
            changed_functions(&source_path("src/input.rs"), &[], before, after, current)
        };
        let result = compare(&baseline, &changed, &working).expect("public change is selectable");
        assert!(!result.declarations_changed);
        assert_eq!(result.functions.len(), 1);
        let function = result.functions.first().expect("one function");
        assert_eq!(function.identity.as_inner(), &format!("inner::{first}"));
        assert_eq!(
            prefix_strings(function.suites.unit_prefixes()),
            [format!("inner::tests::{first}::")]
        );
        assert_eq!(
            prefix_strings(function.suites.property_prefixes()),
            [format!("inner::proptests::{first}::")]
        );
        assert_eq!(
            working.get(function.span.range()),
            Some(format!("pub fn {first}() -> u16 {{ {new} }}").as_str())
        );
        let private_scope = compare(&baseline, &code(old, new, "B"), &code(old, new, "B"))
            .expect("private change under public contracts");
        assert!(private_scope.declarations_changed);
        assert_eq!(private_scope.functions.len(), 1);
        let helper = private_scope.functions.first().expect("selected helper");
        assert_eq!(helper.identity.as_inner(), "inner::helper");
        assert_eq!(
            prefix_strings(helper.suites.unit_prefixes()),
            [
                format!("inner::tests::{first}::"),
                format!("inner::tests::{second}::")
            ]
        );
        assert_eq!(
            prefix_strings(helper.suites.property_prefixes()),
            [
                format!("inner::proptests::{first}::"),
                format!("inner::proptests::{second}::")
            ]
        );
        assert!(compare(&baseline, "", "").is_err());
        assert!(compare(&baseline, &changed, "").is_err());
        private_helper_lifecycle(&baseline, old);
        check_suite_ownership(first, second, old, new);
        nested_owners(first);
        let aliases = format!(
            "impl<A> Foo<A>{{ pub fn {first}()->u16{{{old}}} }} impl<B> Foo<B>{{pub fn {first}() {{}}}}"
        );
        let new_aliases = aliases.replace(&format!("{{{old}}}"), &format!("{{{new}}}"));
        assert!(matches!(
            compare(&aliases, &new_aliases, &new_aliases).expect_err("ambiguous prefix"),
            super::SelectionError::AmbiguousTestOwner { identity }
                if identity.contains(first)
        ));
    }

    /// Exercise private direct-test rejection, named test edits, orphan test modules, and test additions.
    fn check_suite_ownership(first: &str, second: &str, old: u16, new: u16) {
        let compare = |before: &str, after: &str, current: &str| {
            changed_functions(&source_path("src/input.rs"), &[], before, after, current)
        };
        for class in ["tests", "proptests"] {
            let private = format!(
                "pub fn {first}() {{}} fn helper()->u16{{{old}}} #[cfg(test)] mod {class} {{mod helper {{}}}}"
            );
            let valid = private.replace("mod helper {", &format!("mod {first} {{"));
            let edited_valid = valid.replace(&format!("{{{old}}}"), &format!("{{{new}}}"));
            assert!(compare(&valid, &edited_valid, &edited_valid).is_ok());
            let mutant = private.replace(&format!("{{{old}}}"), &format!("{{{new}}}"));
            assert!(matches!(
                compare(&private, &mutant, &mutant).expect_err("private test module"),
                super::SelectionError::PrivateDirectTestModule { identity } if identity == "helper"
            ));
            let named = format!(
                "pub fn {first}(){{}} pub fn {second}(){{}} #[cfg(test)] mod {class} {{mod {first} {{#[test] fn case(){{let _={old};}}}}}}"
            );
            let edited = named.replace(&format!("={old};"), &format!("={new};"));
            let scoped = compare(&named, &edited, &edited).expect("test edit");
            assert_eq!(scoped.functions.len(), 1);
            assert_eq!(scoped.functions.first().expect("owner").name, first);
            let extra = format!("{named} mod foreign {{ pub fn {first}() {{}} }}");
            let orphan = extra.replace(&format!("mod {first} {{#[test]"), "mod orphan {#[test]");
            assert!(compare(&extra, &orphan, &orphan).is_err());
            let add = format!("pub fn {first}(){{}}");
            let with_test = format!(
                "{add} #[cfg(test)] mod {class} {{mod {first} {{#[test] fn new_test(){{}}}}}}"
            );
            assert_eq!(
                compare(&add, &with_test, &with_test)
                    .expect("added test")
                    .functions
                    .len(),
                1
            );
        }
    }
}
