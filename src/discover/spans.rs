//! Model-typed function spans for one located source file
//! (ARCHITECTURE Sections 7.1 and 7.3).
//!
//! The ratified Stage 0.4 index reports a file-local identity: the
//! module path inside the file, the owner, the item name, and the
//! owned byte span covering outer attributes through closing brace.
//! This module lifts that report into the canonical identity of IDEA
//! Section 5.2 by prefixing the file's own module path and naming the
//! Cargo target that compiles it. Exact parser-origin identities
//! outside the model's grammar or bounds become explicit unsupported
//! projections; every other name, path, or span failure is a typed
//! discovery refusal rather than a silently truncated identity.
//!
//! The raw index is retained beside its projections because the
//! ratified historical-to-current mapper reads it directly. Every raw
//! function has exactly one supported model identity or one explicit
//! unsupported-identity record; a missing or ambiguous projection is
//! internal corruption and fails closed.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible lifting is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the lifting pipeline from parsed file to model identity"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each lifting step is one named single-call helper so the conversion stays reviewable"
)]

use crate::cargo::Location;
use crate::discover::activity::{self, cfg_activity};
use crate::failure::FailureClass;
use crate::model::function::{
    self, CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
    ModulePath, Owner, SourceRange, TargetFunction, TraitPath, TypePath, Visibility,
};
use crate::model::repository::RepositoryPath;
use crate::source::config::Configuration;
use crate::source::index::{
    self, ExplicitInputs as IndexExplicitInputs, Exposure, Function, Index, Owner as IndexOwner,
};
use core::error;
use core::fmt;
use core::ops::Range;

/// One failure while lifting a parsed file into model identity.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the lifting refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The file did not index.
    Index {
        /// The file that did not index.
        file: RepositoryPath,
        /// The underlying indexing failure.
        source: index::Error,
    },
    /// A reported identity component lies outside the validated model.
    Identity {
        /// The file that reported it.
        file: RepositoryPath,
        /// The component's rendering.
        component: String,
        /// The underlying model failure, boxed so a refusal stays
        /// small enough to return by value.
        source: Box<function::Error>,
    },
    /// A reported owned span lies outside the addressable source
    /// carrier.
    Span {
        /// The file that reported it.
        file: RepositoryPath,
        /// The reported span.
        span: Range<usize>,
    },
    /// A configuration outcome could not be explained.
    Activity {
        /// The file that reported it.
        file: RepositoryPath,
        /// The underlying evidence failure.
        source: activity::Error,
    },
    /// A raw function has other than one explicit lifted-or-skipped
    /// projection in its owning file index.
    Correspondence {
        /// The file carrying the inconsistent index.
        file: RepositoryPath,
        /// The raw function's owned byte span.
        span: Range<usize>,
        /// The number of matching raw entries.
        raw_matches: usize,
        /// The number of matching lifted and skipped projections.
        projected_matches: usize,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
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
            Self::Index { file, source } => write!(f, "{file} did not index: {source}"),
            Self::Identity {
                file,
                component,
                source,
            } => write!(f, "{file} names an unusable {component}: {source}"),
            Self::Span { file, span } => write!(
                f,
                "{file} reports the unusable owned span {}..{}",
                span.start, span.end
            ),
            Self::Activity { file, source } => write!(f, "{file}: {source}"),
            Self::Correspondence {
                file,
                span,
                raw_matches,
                projected_matches,
            } => write!(
                f,
                "{file} has {raw_matches} raw functions and {projected_matches} projections at bytes {}..{}",
                span.start, span.end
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
            Self::Index { source, .. } => Some(source),
            Self::Identity { source, .. } => Some(source.as_ref()),
            Self::Activity { source, .. } => Some(source),
            Self::Span { .. } | Self::Correspondence { .. } => None,
        }
    }
}

/// One indexed function with its canonical identity, the source it
/// occupies, and the evidence discovery reads.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::partial_pub_fields,
    reason = "the private parser proof closes external construction while the evidence fields remain readable"
)]
pub struct IndexedFunction {
    /// The canonical identity and the source it occupies.
    pub id: FunctionId,
    /// Whether the function is a public contract or a private detail.
    pub visibility: Visibility,
    /// The configuration activity of the function's own and ancestor
    /// gates, with the predicate that explains a refusal.
    pub activity: CfgActivity,
    /// The owned byte span, as the raw range hunk intersection reads.
    pub span: Range<usize>,
    /// The one-based declaration line; corroborating evidence only.
    pub line: usize,
    /// Whether the signature accepts an explicit runtime input.
    pub explicit_inputs: ExplicitInputs,
    /// Parser-owned proof that this function is a standard binary entrypoint.
    entrypoint: Option<BinaryEntrypointProof>,
}

/// Opaque parser-owned proof that a function is a no-input root binary `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BinaryEntrypointProof {
    /// The exact parser-confirmed function identity.
    id: FunctionId,
}

impl BinaryEntrypointProof {
    /// Creates the proof after source indexing confirms every entrypoint fact.
    fn new(id: &FunctionId) -> Self {
        Self { id: id.clone() }
    }

    /// Returns the exact parser-confirmed function identity.
    pub(crate) const fn id(&self) -> &FunctionId {
        &self.id
    }
}

impl IndexedFunction {
    /// Admits a parsed definition without discarding binary-entrypoint proof.
    pub(crate) fn target(&self) -> Result<TargetFunction, function::Error> {
        if self.visibility == Visibility::BinaryEntrypoint {
            let proof = self
                .entrypoint()
                .ok_or_else(|| function::Error::InvalidEntrypoint {
                    function: self.id.key.qualified(),
                })?;
            Ok(TargetFunction::binary_entrypoint(proof))
        } else {
            TargetFunction::new(
                self.id.clone(),
                self.visibility,
                self.explicit_inputs,
                &self.activity,
            )
        }
    }

    /// Returns parser-owned entrypoint proof when source established it.
    pub(crate) const fn entrypoint(&self) -> Option<&BinaryEntrypointProof> {
        self.entrypoint.as_ref()
    }

    /// Builds a non-entrypoint indexed function for evidence-focused tests.
    #[cfg(test)]
    pub(crate) const fn for_test(
        id: FunctionId,
        visibility: Visibility,
        activity: CfgActivity,
        span: Range<usize>,
        line: usize,
        explicit_inputs: ExplicitInputs,
    ) -> Self {
        Self {
            id,
            visibility,
            activity,
            span,
            line,
            explicit_inputs,
            entrypoint: None,
        }
    }
}

/// One parser-confirmed Rust function whose identity cannot be
/// projected exactly into the supported model.
#[expect(
    clippy::exhaustive_structs,
    reason = "an unsupported function is exactly its stable description and owned range"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedFunction {
    /// The stable source-identity refusal description.
    pub description: String,
    /// The parser-confirmed function-owned byte span.
    pub span: Range<usize>,
}

/// One newly parsed function projection before it enters the file-owned
/// supported or unsupported collection.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "the private one-step projection preserves affine ownership without allocation"
)]
enum ParsedFunction {
    /// The raw function lifted into the exact model.
    Lifted(IndexedFunction),
    /// The parser-origin identity lies outside the exact model projection.
    Unsupported(UnsupportedFunction),
}

/// The exact projection of one raw function in a [`FileIndex`].
#[expect(
    clippy::exhaustive_enums,
    reason = "a raw function is either lifted exactly or explicitly unsupported"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionProjection<'index> {
    /// The raw function has one exact supported model identity.
    Lifted(&'index IndexedFunction),
    /// Rust parsed the function, but its identity is outside the
    /// supported exact model projection.
    Unsupported(&'index UnsupportedFunction),
}

/// One parsed source file: its raw index and exact supported-or-skipped
/// function projections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIndex {
    /// The file, relative to the repository root.
    file: RepositoryPath,
    /// The target that compiles the file and the module it carries.
    location: Location,
    /// The ratified Stage 0.4 index of the file.
    raw: Index,
    /// The lifted functions, in the raw index's function order.
    functions: Vec<IndexedFunction>,
    /// Parser-confirmed functions whose exact identity lies outside
    /// the supported model, in raw discovery order.
    unsupported: Vec<UnsupportedFunction>,
}

impl FileIndex {
    /// Parses and lifts one located source file.
    ///
    /// # Errors
    ///
    /// Returns an error when the file does not parse, a configuration
    /// gate cannot be evaluated, a parser-origin identity fails for a
    /// reason other than the model's exact grammar or bounds, a span
    /// is unusable, or raw-to-projection correspondence is corrupted.
    /// Parser-confirmed identities outside the model's exact grammar
    /// or bounds become explicit unsupported projections.
    #[inline]
    pub fn parse(
        source: &str,
        file: RepositoryPath,
        location: Location,
        configuration: &Configuration,
    ) -> Result<Self, Error> {
        Self::parse_with(source, file, location, configuration, lift)
    }

    /// Parses through one injected raw-to-model projection boundary.
    fn parse_with(
        source: &str,
        file: RepositoryPath,
        location: Location,
        configuration: &Configuration,
        lift_function: fn(
            &Function,
            &str,
            &RepositoryPath,
            &Location,
        ) -> Result<IndexedFunction, Error>,
    ) -> Result<Self, Error> {
        let raw = Index::parse(source, configuration).map_err(|failure| Error::Index {
            file: file.clone(),
            source: failure,
        })?;
        let mut functions = Vec::new();
        let mut unsupported = Vec::new();
        for function in raw.functions() {
            if let Some(module) = location.module.unsupported() {
                unsupported.push(UnsupportedFunction {
                    description: format!("logical module {module} has an unsupported identity"),
                    span: function.span.clone(),
                });
                continue;
            }
            match parsed_function(
                function,
                &location,
                lift_function(function, source, &file, &location),
            )? {
                ParsedFunction::Lifted(mut lifted) => {
                    if raw.standard_entrypoint() && lifted.id.key.has_entrypoint_shape() {
                        if lifted.explicit_inputs == ExplicitInputs::None {
                            lifted.visibility = Visibility::BinaryEntrypoint;
                            lifted.entrypoint = Some(BinaryEntrypointProof::new(&lifted.id));
                        } else {
                            unsupported.push(UnsupportedFunction {
                                description: format!(
                                    "standard binary entrypoint {} accepts an explicit runtime input",
                                    lifted.id.key.qualified()
                                ),
                                span: lifted.span,
                            });
                            continue;
                        }
                    }
                    functions.push(lifted);
                }
                ParsedFunction::Unsupported(skipped) => unsupported.push(skipped),
            }
        }
        Ok(Self {
            file,
            location,
            raw,
            functions,
            unsupported,
        })
    }

    /// The file, relative to the repository root.
    #[inline]
    #[must_use]
    pub const fn file(&self) -> &RepositoryPath {
        &self.file
    }

    /// The target that compiles the file and the module it carries.
    #[inline]
    #[must_use]
    pub const fn location(&self) -> &Location {
        &self.location
    }

    /// The ratified Stage 0.4 index of the file.
    #[inline]
    #[must_use]
    pub const fn raw(&self) -> &Index {
        &self.raw
    }

    /// The lifted functions, in discovery order.
    #[inline]
    #[must_use]
    pub fn functions(&self) -> &[IndexedFunction] {
        &self.functions
    }

    /// Parser-confirmed functions outside the supported identity model.
    #[inline]
    #[must_use]
    pub(crate) fn unsupported_functions(&self) -> &[UnsupportedFunction] {
        &self.unsupported
    }

    /// The one exact lifted-or-skipped projection carrying a raw index
    /// entry.
    ///
    /// # Errors
    ///
    /// Returns an error when `raw` is not exactly one entry in this
    /// file or when its span has other than one projection. Those
    /// shapes are internal correspondence corruption, not expected
    /// unsupported source syntax.
    #[inline]
    pub fn projection(&self, raw: &Function) -> Result<FunctionProjection<'_>, Error> {
        let raw_matches = self
            .raw
            .functions()
            .into_iter()
            .filter(|candidate| *candidate == raw)
            .count();
        let mut lifted = self
            .functions
            .iter()
            .filter(|function| function.span == raw.span);
        let lifted_first = lifted.next();
        let mut unsupported = self
            .unsupported
            .iter()
            .filter(|function| function.span == raw.span);
        let unsupported_first = unsupported.next();
        let projected_matches = self
            .functions
            .iter()
            .map(|function| &function.span)
            .chain(self.unsupported.iter().map(|function| &function.span))
            .filter(|span| **span == raw.span)
            .count();
        match (
            raw_matches,
            projected_matches,
            lifted_first,
            unsupported_first,
        ) {
            (1, 1, Some(function), None) => Ok(FunctionProjection::Lifted(function)),
            (1, 1, None, Some(function)) => Ok(FunctionProjection::Unsupported(function)),
            (_, _, _, _) => Err(Error::Correspondence {
                file: self.file.clone(),
                span: raw.span.clone(),
                raw_matches,
                projected_matches,
            }),
        }
    }

    /// Removes the lifted side of the raw-to-model correspondence for
    /// fail-closed invariant testing.
    #[cfg(test)]
    pub(crate) fn without_lifted_functions(mut self) -> Self {
        self.functions.clear();
        self
    }
}

/// The stable description of one parser-confirmed identity the model
/// cannot project exactly.
fn unsupported_description(function: &Function, location: &Location, failure: &Error) -> String {
    let qualified = function.identity.qualified();
    let located = if location.module.is_root() {
        qualified
    } else {
        format!("{}::{qualified}", location.module)
    };
    format!("function {located} has an unsupported identity: {failure}")
}

/// Separates one successful or explicitly unsupported parser-origin identity
/// from every failure that must remain fail-closed.
fn parsed_function(
    function: &Function,
    location: &Location,
    projection: Result<IndexedFunction, Error>,
) -> Result<ParsedFunction, Error> {
    match projection {
        Ok(candidate) => Ok(ParsedFunction::Lifted(candidate)),
        Err(failure @ Error::Identity { .. })
            if function.identity.has_extended_identifier()
                || exceeds_model_identity_bound(&failure) =>
        {
            Ok(ParsedFunction::Unsupported(UnsupportedFunction {
                description: unsupported_description(function, location, &failure),
                span: function.span.clone(),
            }))
        }
        Err(failure) => Err(failure),
    }
}

/// Whether one parser-origin identity projection failed only at an exact
/// model length or depth bound.
fn exceeds_model_identity_bound(failure: &Error) -> bool {
    let Error::Identity { source, .. } = failure else {
        return false;
    };
    let function::Error::TooLong {
        domain,
        limit,
        length,
    } = source.as_ref()
    else {
        return false;
    };
    ((*domain == "identifier length" && *limit == function::MAX_IDENTIFIER_BYTES)
        || ((*domain == "module path depth" || *domain == "type path depth")
            && *limit == function::MAX_PATH_COMPONENTS)
        || (*domain == "trait generic argument count" && *limit == function::MAX_TRAIT_ARGUMENTS))
        && *length > *limit
}

/// Lifts one raw indexed function into model identity.
fn lift(
    function: &Function,
    source: &str,
    file: &RepositoryPath,
    location: &Location,
) -> Result<IndexedFunction, Error> {
    let file_module = location
        .module
        .supported()
        .ok_or_else(|| Error::Correspondence {
            file: file.clone(),
            span: function.span.clone(),
            raw_matches: 1,
            projected_matches: 0,
        })?;
    let key = FunctionKey {
        target: location.target.clone(),
        module_path: module_path(file_module, &function.identity.module_path, file)?,
        owner: owner(&function.identity.owner, file)?,
        name: identifier(&function.identity.name, "function name", file)?,
    };
    let activity = cfg_activity(
        function.activity,
        function.evidence.as_ref(),
        source,
        &key.qualified(),
    )
    .map_err(|failure| Error::Activity {
        file: file.clone(),
        source: failure,
    })?;
    Ok(IndexedFunction {
        id: FunctionId {
            key,
            file: file.clone(),
            span: source_range(&function.span, file)?,
        },
        visibility: visibility(function.exposure),
        activity,
        span: function.span.clone(),
        line: function.line,
        explicit_inputs: explicit_inputs(function.explicit_inputs),
        entrypoint: None,
    })
}

/// The model input shape corresponding to one raw index report.
const fn explicit_inputs(reported: IndexExplicitInputs) -> ExplicitInputs {
    match reported {
        IndexExplicitInputs::None => ExplicitInputs::None,
        IndexExplicitInputs::Present => ExplicitInputs::Present,
    }
}

/// The canonical module path: the file's own path extended by the
/// in-file module nesting the index reported.
fn module_path(
    file_module: &ModulePath,
    nested: &[String],
    file: &RepositoryPath,
) -> Result<ModulePath, Error> {
    let mut components: Vec<Identifier> = file_module.components().to_vec();
    for component in nested {
        components.push(identifier(component, "module component", file)?);
    }
    ModulePath::new(components).map_err(|source| Error::Identity {
        file: file.clone(),
        component: "module path".to_owned(),
        source: Box::new(source),
    })
}

/// The canonical owner of one function.
fn owner(reported: &IndexOwner, file: &RepositoryPath) -> Result<Owner, Error> {
    match reported {
        IndexOwner::Free => Ok(Owner::Free),
        IndexOwner::Inherent { type_name } => Ok(Owner::Inherent {
            type_path: type_path(type_name, file)?,
        }),
        IndexOwner::Trait {
            trait_name,
            type_name,
        } => Ok(Owner::Trait {
            trait_path: trait_path(trait_name, file)?,
            type_path: type_path(type_name, file)?,
        }),
    }
}

/// One validated type or trait path.
fn type_path(text: &str, file: &RepositoryPath) -> Result<TypePath, Error> {
    TypePath::parse(text).map_err(|source| Error::Identity {
        file: file.clone(),
        component: format!("type path {text}"),
        source: Box::new(source),
    })
}

/// One validated trait path.
fn trait_path(text: &str, file: &RepositoryPath) -> Result<TraitPath, Error> {
    TraitPath::parse(text).map_err(|source| Error::Identity {
        file: file.clone(),
        component: format!("trait path {text}"),
        source: Box::new(source),
    })
}

/// One validated identifier.
fn identifier(text: &str, component: &str, file: &RepositoryPath) -> Result<Identifier, Error> {
    Identifier::parse(text).map_err(|source| Error::Identity {
        file: file.clone(),
        component: format!("{component} {text}"),
        source: Box::new(source),
    })
}

/// One validated owned source range.
fn source_range(span: &Range<usize>, file: &RepositoryPath) -> Result<SourceRange, Error> {
    let unusable = || Error::Span {
        file: file.clone(),
        span: span.clone(),
    };
    let start = u32::try_from(span.start).map_err(|_error| unusable())?;
    let end = u32::try_from(span.end).map_err(|_error| unusable())?;
    let length = end.checked_sub(start).ok_or_else(unusable)?;
    SourceRange::new(start, length).map_err(|_error| unusable())
}

/// The contract visibility one exposure records.
const fn visibility(exposure: Exposure) -> Visibility {
    match exposure {
        Exposure::Exported => Visibility::PublicContract,
        Exposure::Local => Visibility::PrivateImplementation,
    }
}

/// The Cargo target one location names.
#[inline]
#[must_use]
pub const fn target(location: &Location) -> &CargoTarget {
    &location.target
}

#[cfg(test)]
/// Span-lifting tests: the canonical identity, owned span, and
/// visibility every supported function shape produces, grouped by
/// contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
#[expect(
    clippy::panic,
    reason = "let-else destructuring in tests refuses with a panic by design"
)]
mod tests {
    use super::{FileIndex, lift};
    use crate::cargo::Location;
    use crate::model::function::{CargoTarget, ModulePath, PackageName, TargetKind, TargetName};
    use crate::model::repository::RepositoryPath;
    use crate::source::config::{Activity, Configuration};
    use crate::source::index::{
        ExplicitInputs as IndexExplicitInputs, Exposure, Function, Identity, Owner,
    };
    use core::ops::Range;
    use fixture_harness::source::Assembly;

    /// The evaluation set every test lifts under.
    pub(super) fn configuration() -> Configuration {
        Configuration::new(&["unix"], &[], &[]).expect("the configuration must build")
    }

    /// The location of `src/model.rs` in the `alpha` library.
    pub(super) fn location() -> Location {
        Location {
            target: CargoTarget {
                package: PackageName::parse("alpha").expect("the package must parse"),
                name: TargetName::parse("alpha").expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module: ModulePath::parse("model")
                .expect("the module must parse")
                .into(),
        }
    }

    /// The parsed index of one assembled fixture file.
    fn indexed(assembly: &Assembly) -> FileIndex {
        FileIndex::parse(
            &assembly.text(),
            RepositoryPath::parse("src/model.rs").expect("the path must parse"),
            location(),
            &configuration(),
        )
        .expect("the file must index")
    }

    /// The parsed index of one root binary fixture.
    pub(super) fn binary(source: &str) -> FileIndex {
        let mut binary = location();
        binary.target.kind = TargetKind::Binary;
        binary.module = ModulePath::default().into();
        FileIndex::parse(source, file(), binary, &configuration())
            .expect("the binary source must index")
    }

    /// Every lifted function's qualified rendering, in order.
    fn qualified(index: &FileIndex) -> Vec<String> {
        index
            .functions()
            .iter()
            .map(|function| function.id.key.qualified())
            .collect()
    }

    /// One raw function report for boundary-lifting tests.
    fn function(identity: Identity, span: Range<usize>) -> Function {
        Function {
            identity,
            span,
            impl_header: None,
            line: 1,
            activity: Activity::Active,
            evidence: None,
            exposure: Exposure::Exported,
            explicit_inputs: IndexExplicitInputs::Present,
        }
    }

    /// One raw free-function identity.
    fn identity() -> Identity {
        Identity {
            module_path: Vec::new(),
            owner: Owner::Free,
            name: "run".to_owned(),
        }
    }

    /// One canonical fixture file.
    fn file() -> RepositoryPath {
        RepositoryPath::parse("src/model.rs").expect("the path must parse")
    }

    /// Error and raw-to-model boundary contracts.
    mod boundary_contract {
        use super::super::{
            Error, IndexedFunction, module_path, owner, source_range, target,
            unsupported_description,
        };
        use super::{
            FileIndex, Function, Owner, configuration, file, function, identity, lift, location,
        };
        use crate::cargo::{Location, ModuleIndex, SourceTarget};
        use crate::discover::activity;
        use crate::failure::FailureClass;
        use crate::model::function::{Identifier, MAX_PATH_COMPONENTS, ModulePath, PackageName};
        use crate::model::repository::RepositoryPath;
        use crate::source::config::{Activity, Configuration};
        use crate::source::index;
        use core::error::Error as _;
        use core::ops::Range;

        #[test]
        fn error_variants_retain_their_classes_sources_and_renderings() {
            let model = Identifier::parse("").expect_err("an empty identifier must refuse");
            let errors = [
                Error::Index {
                    file: file(),
                    source: index::Error::Parse {
                        message: "broken".to_owned(),
                    },
                },
                Error::Identity {
                    file: file(),
                    component: "function name".to_owned(),
                    source: Box::new(model),
                },
                Error::Span {
                    file: file(),
                    span: Range { start: 2, end: 1 },
                },
                Error::Activity {
                    file: file(),
                    source: activity::Error::MissingEvidence {
                        qualified: "model::run".to_owned(),
                        outcome: "inactive",
                    },
                },
                Error::Correspondence {
                    file: file(),
                    span: 0..1,
                    raw_matches: 1,
                    projected_matches: 0,
                },
            ];
            for error in errors {
                let sourced = matches!(
                    error,
                    Error::Index { .. } | Error::Identity { .. } | Error::Activity { .. }
                );
                assert_eq!(error.class(), FailureClass::Discovery);
                assert_eq!(error.source().is_some(), sourced);
                assert!(!error.to_string().is_empty());
            }
        }

        #[test]
        fn lift_rejects_each_invalid_raw_identity_component() {
            let cases = [
                Function {
                    identity: index::Identity {
                        module_path: vec![String::new()],
                        ..identity()
                    },
                    ..function(identity(), 0..1)
                },
                Function {
                    identity: index::Identity {
                        owner: Owner::Inherent {
                            type_name: String::new(),
                        },
                        ..identity()
                    },
                    ..function(identity(), 0..1)
                },
                Function {
                    identity: index::Identity {
                        name: String::new(),
                        ..identity()
                    },
                    ..function(identity(), 0..1)
                },
            ];
            for raw in cases {
                assert!(matches!(
                    lift(&raw, "", &file(), &location()),
                    Err(Error::Identity { .. })
                ));
            }
        }

        #[test]
        fn file_parse_propagates_an_injected_non_identity_lift_failure() {
            fn span_failure(
                function: &Function,
                _source: &str,
                file: &RepositoryPath,
                _location: &Location,
            ) -> Result<IndexedFunction, Error> {
                Err(Error::Span {
                    file: file.clone(),
                    span: function.span.clone(),
                })
            }
            let source = "fn run() {}\n";

            let error =
                FileIndex::parse_with(source, file(), location(), &configuration(), span_failure)
                    .expect_err("a non-identity lift failure must remain fail-closed");

            assert!(matches!(
                error,
                Error::Span {
                    file: observed_file,
                    span,
                } if observed_file == file() && source.get(span.clone()) == Some("fn run() {}")
            ));
        }

        #[test]
        fn lift_rejects_an_invalid_raw_span() {
            assert!(matches!(
                lift(&function(identity(), 1..1), "", &file(), &location()),
                Err(Error::Span { .. })
            ));
        }

        #[test]
        fn lift_rejects_an_unexplained_non_active_function() {
            let mut raw = function(identity(), 0..1);
            raw.activity = Activity::Inactive;
            assert!(matches!(
                lift(&raw, "x", &file(), &location()),
                Err(Error::Activity { .. })
            ));
        }

        #[test]
        fn unsupported_description_prefixes_the_non_root_file_module() {
            let raw = function(
                index::Identity {
                    name: "r#type".to_owned(),
                    ..identity()
                },
                0..1,
            );
            let failure = Error::Identity {
                file: file(),
                component: "function name r#type".to_owned(),
                source: Box::new(
                    Identifier::parse("r#type").expect_err("a raw model identifier must refuse"),
                ),
            };

            let description = unsupported_description(&raw, &location(), &failure);

            assert_eq!(
                description,
                "function model::r#type has an unsupported identity: src/model.rs names an unusable function name r#type: identifier is malformed: character '#' is not allowed in an identifier"
            );

            let root = Location {
                target: location().target,
                module: ModulePath::default().into(),
            };
            assert_eq!(
                unsupported_description(&raw, &root, &failure),
                "function r#type has an unsupported identity: src/model.rs names an unusable function name r#type: identifier is malformed: character '#' is not allowed in an identifier"
            );
        }

        #[test]
        fn lift_refuses_an_unsupported_file_module_as_correspondence_corruption() {
            let root = RepositoryPath::parse("src/lib.rs").expect("the root path must parse");
            let unsupported_file =
                RepositoryPath::parse("src/caf\u{e9}.rs").expect("the module path must parse");
            let target = SourceTarget {
                target: location().target,
                root,
            };
            let source = |path: &RepositoryPath| match path.to_string().as_str() {
                "src/lib.rs" => Some("mod caf\u{e9};".to_owned()),
                "src/café.rs" => Some("fn run() {}".to_owned()),
                _ => None,
            };
            let configuration =
                Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
            let configured = |_package: &PackageName| Some(&configuration);
            let modules = ModuleIndex::from_sources(vec![target], &source, &source, &configured)
                .expect("the unsupported logical module must resolve physically");
            let unsupported = modules
                .locate(&unsupported_file)
                .expect("the module claim must be unambiguous")
                .expect("the module source must be claimed");

            let error = lift(
                &function(identity(), 0..1),
                "x",
                &unsupported_file,
                &unsupported,
            )
            .expect_err("the defensive lift boundary must refuse unsupported ownership");

            assert!(matches!(
                error,
                Error::Correspondence {
                    file: reported_file,
                    raw_matches: 1,
                    projected_matches: 0,
                    ..
                } if reported_file == unsupported_file
            ));
        }

        #[test]
        fn module_path_rejects_invalid_and_excess_nested_components() {
            let root = ModulePath::default();
            module_path(&root, &[String::new()], &file())
                .expect_err("an empty component must refuse");
            let deepest = ModulePath::parse(&vec!["a"; MAX_PATH_COMPONENTS].join("::"))
                .expect("the deepest path must parse");
            module_path(&deepest, &["b".to_owned()], &file())
                .expect_err("an excessive module depth must refuse");
        }

        #[test]
        fn trait_owner_rejects_each_invalid_type_path() {
            for reported in [
                Owner::Trait {
                    trait_name: String::new(),
                    type_name: "Type".to_owned(),
                },
                Owner::Trait {
                    trait_name: "Trait".to_owned(),
                    type_name: String::new(),
                },
            ] {
                owner(&reported, &file()).expect_err("an invalid owner path must refuse");
            }
        }

        #[test]
        fn source_range_rejects_every_unrepresentable_range_shape() {
            let beyond = usize::try_from(u64::from(u32::MAX).wrapping_add(1))
                .expect("the platform must address beyond u32");
            for span in [beyond..beyond, 0..beyond, Range { start: 2, end: 1 }, 1..1] {
                assert!(matches!(
                    source_range(&span, &file()),
                    Err(Error::Span { .. })
                ));
            }
        }

        #[test]
        fn target_returns_the_locations_target() {
            let located = location();
            assert_eq!(target(&located), &located.target);
        }
    }

    mod file {
        use super::{Assembly, indexed};
        use crate::model::repository::RepositoryPath;
        use fixture_harness::source::FREE_FUNCTION;

        #[test]
        fn returns_the_indexed_repository_path() {
            let index = indexed(&Assembly::new().with(FREE_FUNCTION));
            let expected = RepositoryPath::parse("src/model.rs").expect("the path must parse");

            let file = index.file();

            assert_eq!(file, &expected);
        }
    }

    mod binary_entrypoint_proof {
        mod id {
            use super::super::binary;

            #[test]
            fn retains_the_exact_parser_confirmed_identity() {
                let index = binary("fn main() {}");
                let function = index
                    .functions()
                    .first()
                    .expect("one entrypoint must be indexed");
                let proof = function
                    .entrypoint()
                    .expect("the standard entrypoint must carry proof");

                assert_eq!(proof.id(), &function.id);
            }
        }
    }

    mod indexed_function {
        mod target {
            use super::super::binary;
            use crate::model::function::{Error, Visibility};

            #[test]
            fn preserves_parser_proof_only_for_root_main() {
                let main_index = binary("fn main() {}");
                let main = main_index
                    .functions()
                    .first()
                    .expect("main must be indexed");
                assert_eq!(
                    main.target()
                        .expect("parser-owned root main must be admitted")
                        .visibility(),
                    Visibility::BinaryEntrypoint
                );

                let mut unproved = main.clone();
                unproved.entrypoint = None;
                assert!(matches!(
                    unproved.target(),
                    Err(Error::InvalidEntrypoint { .. })
                ));

                let helper_index = binary("fn helper() {}");
                let helper = helper_index
                    .functions()
                    .first()
                    .expect("helper must be indexed");
                assert_eq!(
                    helper
                        .target()
                        .expect("ordinary helper must be admitted")
                        .visibility(),
                    Visibility::PrivateImplementation
                );
            }
        }

        mod entrypoint {
            use super::super::binary;

            #[test]
            fn exposes_proof_only_for_the_standard_entrypoint() {
                let entrypoint = binary("fn main() {}");
                let ordinary = binary("fn helper() {}");

                assert!(
                    entrypoint
                        .functions()
                        .first()
                        .is_some_and(|function| function.entrypoint().is_some())
                );
                assert!(
                    ordinary
                        .functions()
                        .first()
                        .is_some_and(|function| function.entrypoint().is_none())
                );
            }
        }
    }

    mod file_index {
        mod parse {
            use super::super::super::{
                Error, FileIndex, FunctionProjection, exceeds_model_identity_bound,
            };
            use super::super::{Assembly, configuration, file, indexed, location, qualified};
            use crate::model::function::{
                self, ExplicitInputs, FunctionKind, MAX_IDENTIFIER_BYTES, MAX_PATH_COMPONENTS,
                MAX_TRAIT_ARGUMENTS, Visibility,
            };
            use crate::model::repository::RepositoryPath;
            use crate::source::index::Entry;
            use fixture_harness::source::{
                ALPHA_IMPL, FREE_FUNCTION, GENERIC_FUNCTION, NESTED_MODULE, SPEAK_IMPL,
                TEST_MODULE, TYPE_ITEMS,
            };

            #[test]
            fn admits_only_standard_root_binary_main() {
                let mut binary = location();
                binary.target.kind = function::TargetKind::Binary;
                binary.module = function::ModulePath::default().into();
                for (source, expected) in [
                    ("fn main() {}", Visibility::BinaryEntrypoint),
                    ("pub fn main() {}", Visibility::BinaryEntrypoint),
                    (
                        "#![no_main]\nfn main() {}",
                        Visibility::PrivateImplementation,
                    ),
                    (
                        "#![cfg_attr(unix, no_main)]\nfn main() {}",
                        Visibility::PrivateImplementation,
                    ),
                    (
                        "#![cfg_attr(windows, no_main)]\nfn main() {}",
                        Visibility::BinaryEntrypoint,
                    ),
                    (
                        "mod nested { fn main() {} }",
                        Visibility::PrivateImplementation,
                    ),
                    ("fn helper() {}", Visibility::PrivateImplementation),
                ] {
                    let index = FileIndex::parse(source, file(), binary.clone(), &configuration())
                        .expect("the binary source must index");
                    assert_eq!(index.functions().len(), 1);
                    assert!(
                        index
                            .functions()
                            .iter()
                            .all(|item| item.visibility == expected),
                        "{source}"
                    );
                }
                binary.target.kind = function::TargetKind::Library;
                let library = FileIndex::parse("fn main() {}", file(), binary, &configuration())
                    .expect("the library source must index");
                assert!(
                    library
                        .functions()
                        .iter()
                        .all(|item| item.visibility == Visibility::PrivateImplementation)
                );
            }

            #[test]
            fn refuses_a_root_binary_main_with_an_explicit_input() {
                let mut binary = location();
                binary.target.kind = function::TargetKind::Binary;
                binary.module = function::ModulePath::default().into();

                let index = FileIndex::parse(
                    "fn main(input: u8) { let _ = input; }",
                    file(),
                    binary,
                    &configuration(),
                )
                .expect("the parser-confirmed unsupported entrypoint must index");

                assert!(index.functions().is_empty());
                assert_eq!(
                    index.unsupported_functions(),
                    [super::super::super::UnsupportedFunction {
                        description:
                            "standard binary entrypoint main accepts an explicit runtime input"
                                .to_owned(),
                        span: 0..37,
                    }]
                );
            }

            #[test]
            fn classifies_only_exact_parser_identity_bounds_as_unsupported() {
                let classified = |domain, limit, length| {
                    exceeds_model_identity_bound(&Error::Identity {
                        file: file(),
                        component: "parser-origin identity".to_owned(),
                        source: Box::new(function::Error::TooLong {
                            domain,
                            limit,
                            length,
                        }),
                    })
                };
                let observed = [
                    classified(
                        "identifier length",
                        MAX_IDENTIFIER_BYTES,
                        MAX_IDENTIFIER_BYTES + 1,
                    ),
                    classified(
                        "module path depth",
                        MAX_PATH_COMPONENTS,
                        MAX_PATH_COMPONENTS + 1,
                    ),
                    classified(
                        "type path depth",
                        MAX_PATH_COMPONENTS,
                        MAX_PATH_COMPONENTS + 1,
                    ),
                    classified(
                        "trait generic argument count",
                        MAX_TRAIT_ARGUMENTS,
                        MAX_TRAIT_ARGUMENTS + 1,
                    ),
                    classified(
                        "package name length",
                        MAX_IDENTIFIER_BYTES,
                        MAX_IDENTIFIER_BYTES + 1,
                    ),
                    classified(
                        "identifier length",
                        MAX_IDENTIFIER_BYTES + 1,
                        MAX_IDENTIFIER_BYTES + 2,
                    ),
                    classified(
                        "identifier length",
                        MAX_IDENTIFIER_BYTES,
                        MAX_IDENTIFIER_BYTES,
                    ),
                    classified(
                        "module path depth",
                        MAX_PATH_COMPONENTS + 1,
                        MAX_PATH_COMPONENTS + 2,
                    ),
                    classified(
                        "trait generic argument count",
                        MAX_TRAIT_ARGUMENTS + 1,
                        MAX_TRAIT_ARGUMENTS + 2,
                    ),
                    exceeds_model_identity_bound(&Error::Span {
                        file: file(),
                        span: 0..1,
                    }),
                    exceeds_model_identity_bound(&Error::Identity {
                        file: file(),
                        component: "parser-origin identity".to_owned(),
                        source: Box::new(function::Error::Malformed {
                            domain: "identifier",
                            detail: "unexpected parser drift".to_owned(),
                        }),
                    }),
                ];

                assert_eq!(
                    observed,
                    [
                        true, true, true, true, false, false, false, false, false, false, false,
                    ]
                );
            }

            #[test]
            fn names_a_free_function_below_the_files_own_module() {
                let index = indexed(&Assembly::new().with(FREE_FUNCTION));
                assert_eq!(qualified(&index), vec!["model::double".to_owned()]);
            }

            #[test]
            fn preserves_the_explicit_input_shape() {
                let with_input = indexed(&Assembly::new().with(FREE_FUNCTION));
                let without_input = indexed(&Assembly::new().with(NESTED_MODULE));

                assert_eq!(
                    with_input
                        .functions()
                        .first()
                        .map(|function| function.explicit_inputs),
                    Some(ExplicitInputs::Present)
                );
                assert_eq!(
                    without_input
                        .functions()
                        .first()
                        .map(|function| function.explicit_inputs),
                    Some(ExplicitInputs::None)
                );
            }

            #[test]
            fn covers_the_attributes_documentation_and_body_in_the_owned_span() {
                let assembly = Assembly::new().with(FREE_FUNCTION);
                let text = assembly.text();
                let index = indexed(&assembly);
                let function = index.functions().first().expect("one function must index");
                let span = usize::try_from(function.id.span.start())
                    .expect("the start must convert")
                    ..usize::try_from(function.id.span.end()).expect("the end must convert");
                assert_eq!(text.get(span), Some(FREE_FUNCTION));
            }

            #[test]
            fn distinguishes_same_named_methods_by_owner() {
                let index = indexed(
                    &Assembly::new()
                        .with(TYPE_ITEMS)
                        .with(ALPHA_IMPL)
                        .with(SPEAK_IMPL),
                );
                assert_eq!(
                    qualified(&index),
                    vec![
                        "model::Alpha::name".to_owned(),
                        "model::Alpha::helper".to_owned(),
                        "model::<Speak for Alpha>::speak".to_owned(),
                    ]
                );
            }

            #[test]
            fn reads_the_function_kind_from_the_owner() {
                let index = indexed(&Assembly::new().with(TYPE_ITEMS).with(SPEAK_IMPL));
                let function = index.functions().first().expect("one function must index");
                assert_eq!(function.id.key.kind(), FunctionKind::TraitMethod);
            }

            #[test]
            fn extends_the_module_path_with_in_file_nesting() {
                let index = indexed(&Assembly::new().with(NESTED_MODULE));
                assert_eq!(
                    qualified(&index),
                    vec!["model::outer::inner::deep".to_owned()]
                );
            }

            #[test]
            fn records_a_qualified_item_as_a_public_contract() {
                let index = indexed(&Assembly::new().with(FREE_FUNCTION));
                let function = index.functions().first().expect("one function must index");
                assert_eq!(function.visibility, Visibility::PublicContract);
            }

            #[test]
            fn records_an_unqualified_method_as_a_private_detail() {
                let index = indexed(&Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL));
                let helper = index
                    .functions()
                    .iter()
                    .find(|function| function.id.key.name.text() == "helper")
                    .expect("the helper must index");
                assert_eq!(helper.visibility, Visibility::PrivateImplementation);
            }

            #[test]
            fn records_a_trait_method_as_a_public_contract() {
                let index = indexed(&Assembly::new().with(TYPE_ITEMS).with(SPEAK_IMPL));
                let function = index.functions().first().expect("one function must index");
                assert_eq!(function.visibility, Visibility::PublicContract);
            }

            #[test]
            fn lifts_each_exact_nested_generic_trait_owner() {
                let source = "impl<T> TryFrom<Dag<NestedWorkflow<T>>> for Workflow<T> {\n\
                                  type Error = Error;\n\
                                  fn try_from(_: Dag<NestedWorkflow<T>>) -> Result<Self, Self::Error> { todo!() }\n\
                              }\n\
                              impl<T> TryFrom<RawWorkflow<T>> for Workflow<T> {\n\
                                  type Error = Error;\n\
                                  fn try_from(_: RawWorkflow<T>) -> Result<Self, Self::Error> { todo!() }\n\
                              }\n";

                let index = FileIndex::parse(
                    source,
                    RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                    location(),
                    &configuration(),
                )
                .expect("the nested generic owners must lift");

                assert_eq!(
                    qualified(&index),
                    [
                        "model::<TryFrom<Dag<NestedWorkflow<T>>> for Workflow>::try_from",
                        "model::<TryFrom<RawWorkflow<T>> for Workflow>::try_from",
                    ]
                );
            }

            #[test]
            fn keeps_a_generic_signature_in_one_owned_span() {
                let assembly = Assembly::new().with(GENERIC_FUNCTION);
                let text = assembly.text();
                let index = indexed(&assembly);
                let function = index.functions().first().expect("one function must index");
                let span = usize::try_from(function.id.span.start())
                    .expect("the start must convert")
                    ..usize::try_from(function.id.span.end()).expect("the end must convert");
                assert_eq!(text.get(span), Some(GENERIC_FUNCTION));
            }

            #[test]
            fn lifts_no_function_from_a_test_module() {
                let index = indexed(&Assembly::new().with(TEST_MODULE));
                assert_eq!(qualified(&index), Vec::<String>::new());
            }

            #[test]
            fn refuses_source_that_does_not_parse() {
                let error = FileIndex::parse(
                    "fn broken( {",
                    RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                    location(),
                    &configuration(),
                )
                .expect_err("unparseable source must refuse");
                assert!(
                    error.to_string().contains("did not index"),
                    "unexpected rendering: {error}"
                );
            }

            #[test]
            fn trait_argument_ceiling_lifts_and_the_next_argument_is_non_targeting() {
                let ceiling_arguments = vec!["Arg"; MAX_TRAIT_ARGUMENTS].join(",");
                let excessive_arguments = vec!["Arg"; MAX_TRAIT_ARGUMENTS + 1].join(",");
                let source = format!(
                    "impl Convert<{ceiling_arguments}> for Type {{ fn ceiling() {{}} }}\n\
                     impl Transform<{excessive_arguments}> for Type {{ fn excessive() {{}} }}\n"
                );

                let index = FileIndex::parse(
                    &source,
                    RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                    location(),
                    &configuration(),
                )
                .expect("the excessive generic trait identity must not refuse its file");
                let unsupported = index
                    .raw()
                    .entries()
                    .iter()
                    .find_map(|entry| match entry {
                        Entry::ModuleLevel { description, .. }
                            if description.contains("trait generic argument count") =>
                        {
                            Some(description)
                        }
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleIdentity { .. }
                        | Entry::ModuleLevel { .. }
                        | Entry::Macro { .. } => None,
                    })
                    .expect("the excessive impl must retain its exact bounded refusal");

                assert_eq!(
                    qualified(&index),
                    vec![format!(
                        "model::<Convert<{ceiling_arguments}> for Type>::ceiling"
                    )]
                );
                assert!(
                    unsupported
                        .contains("trait generic argument count is 17, above the limit of 16"),
                    "unexpected unsupported description: {unsupported}"
                );
            }

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "the table covers every bounded function identity component"
            )]
            fn records_each_parser_origin_identity_beyond_a_model_bound_as_unsupported() {
                let overlong = "a".repeat(
                    MAX_IDENTIFIER_BYTES
                        .checked_add(1)
                        .expect("the model bound must permit a boundary witness"),
                );
                let deep_type = vec!["Type"; MAX_PATH_COMPONENTS + 1].join("::");
                let module_depth = MAX_PATH_COMPONENTS;
                let nested = "nested";
                let deep_module = vec![nested; module_depth].join("::");
                let cases = [
                    (
                        format!("fn {overlong}() {{}}\nfn ordinary() {{}}\n"),
                        overlong.clone(),
                        format!("fn {overlong}() {{}}"),
                        format!("model::{overlong}"),
                        format!("function name {overlong}"),
                        "identifier length",
                        MAX_IDENTIFIER_BYTES,
                        overlong.len(),
                    ),
                    (
                        format!("impl {overlong} {{ fn affected() {{}} }}\nfn ordinary() {{}}\n"),
                        "affected".to_owned(),
                        "fn affected() {}".to_owned(),
                        format!("model::{overlong}::affected"),
                        format!("type path {overlong}"),
                        "identifier length",
                        MAX_IDENTIFIER_BYTES,
                        overlong.len(),
                    ),
                    (
                        format!(
                            "impl {overlong} for Type {{ fn affected() {{}} }}\nfn ordinary() {{}}\n"
                        ),
                        "affected".to_owned(),
                        "fn affected() {}".to_owned(),
                        format!("model::<{overlong} for Type>::affected"),
                        format!("trait path {overlong}"),
                        "identifier length",
                        MAX_IDENTIFIER_BYTES,
                        overlong.len(),
                    ),
                    (
                        format!(
                            "impl Trait for {overlong} {{ fn affected() {{}} }}\nfn ordinary() {{}}\n"
                        ),
                        "affected".to_owned(),
                        "fn affected() {}".to_owned(),
                        format!("model::<Trait for {overlong}>::affected"),
                        format!("type path {overlong}"),
                        "identifier length",
                        MAX_IDENTIFIER_BYTES,
                        overlong.len(),
                    ),
                    (
                        format!("mod {overlong} {{ fn affected() {{}} }}\nfn ordinary() {{}}\n"),
                        "affected".to_owned(),
                        "fn affected() {}".to_owned(),
                        format!("model::{overlong}::affected"),
                        format!("module component {overlong}"),
                        "identifier length",
                        MAX_IDENTIFIER_BYTES,
                        overlong.len(),
                    ),
                    (
                        format!("impl {deep_type} {{ fn affected() {{}} }}\nfn ordinary() {{}}\n"),
                        "affected".to_owned(),
                        "fn affected() {}".to_owned(),
                        format!("model::{deep_type}::affected"),
                        format!("type path {deep_type}"),
                        "type path depth",
                        MAX_PATH_COMPONENTS,
                        MAX_PATH_COMPONENTS + 1,
                    ),
                    (
                        format!(
                            "{}fn affected() {{}}{}\nfn ordinary() {{}}\n",
                            format!("mod {nested} {{").repeat(module_depth),
                            "}".repeat(module_depth),
                        ),
                        "affected".to_owned(),
                        "fn affected() {}".to_owned(),
                        format!("model::{deep_module}::affected"),
                        "module path".to_owned(),
                        "module path depth",
                        MAX_PATH_COMPONENTS,
                        MAX_PATH_COMPONENTS + 1,
                    ),
                ];

                for (source, name, owned, expected_qualified, component, domain, limit, length) in
                    cases
                {
                    let index = FileIndex::parse(
                        &source,
                        RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                        location(),
                        &configuration(),
                    )
                    .expect("a parser-origin model-bound identity must not refuse its file");
                    let raw = index
                        .raw()
                        .functions()
                        .into_iter()
                        .find(|function| function.identity.name == name)
                        .expect("the model-bound function must remain in the raw index");
                    let FunctionProjection::Unsupported(unsupported) = index
                        .projection(raw)
                        .expect("the raw function must have one exact projection")
                    else {
                        panic!("a model-bound identity must not lift");
                    };

                    assert_eq!(qualified(&index), vec!["model::ordinary".to_owned()]);
                    assert_eq!(source.get(unsupported.span.clone()), Some(owned.as_str()));
                    assert_eq!(
                    unsupported.description.as_str(),
                    format!(
                        "function {expected_qualified} has an unsupported identity: src/model.rs names an unusable {component}: {domain} is {length}, above the limit of {limit}"
                    )
                    .as_str()
                );
                }
            }

            #[test]
            fn records_extended_function_identities_as_exact_unsupported_projections() {
                let source = "fn ordinary() {}\nfn r#type() {}\nfn caf\u{e9}() {}\n";
                let index = FileIndex::parse(
                    source,
                    RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                    location(),
                    &configuration(),
                )
                .expect("valid Rust identities outside the model must not refuse the file");

                assert_eq!(qualified(&index), vec!["model::ordinary".to_owned()]);
                let projected: Vec<(String, String)> = index
                    .raw()
                    .functions()
                    .into_iter()
                    .map(|raw| {
                        let projection = index
                            .projection(raw)
                            .expect("every raw function must have one projection");
                        match projection {
                            FunctionProjection::Lifted(function) => (
                                function.id.key.qualified(),
                                source
                                    .get(raw.span.clone())
                                    .expect("the lifted span must slice")
                                    .to_owned(),
                            ),
                            FunctionProjection::Unsupported(function) => (
                                function.description.clone(),
                                source
                                    .get(function.span.clone())
                                    .expect("the unsupported span must slice")
                                    .to_owned(),
                            ),
                        }
                    })
                    .collect();
                assert_eq!(
                projected,
                vec![
                    ("model::ordinary".to_owned(), "fn ordinary() {}".to_owned()),
                    (
                        "function model::r#type has an unsupported identity: src/model.rs names an unusable function name r#type: identifier is malformed: character '#' is not allowed in an identifier".to_owned(),
                        "fn r#type() {}".to_owned(),
                    ),
                    (
                        "function model::caf\u{e9} has an unsupported identity: src/model.rs names an unusable function name caf\u{e9}: identifier is malformed: character '\u{e9}' is not allowed in an identifier".to_owned(),
                        "fn caf\u{e9}() {}".to_owned(),
                    ),
                ]
            );
            }

            #[test]
            fn records_functions_below_extended_inline_modules_as_unsupported() {
                let source = "mod r#type { fn raw_nested() {} }\n\
                          mod caf\u{e9} { fn unicode_nested() {} }\n\
                          fn ordinary() {}\n";
                let index = FileIndex::parse(
                    source,
                    RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                    location(),
                    &configuration(),
                )
                .expect("unsupported inline module identities must not refuse supported siblings");

                let projection_names: Vec<&str> = index
                    .raw()
                    .functions()
                    .into_iter()
                    .map(|raw| {
                        match index
                            .projection(raw)
                            .expect("every raw function must have one projection")
                        {
                            FunctionProjection::Lifted(function) => function.id.key.name.text(),
                            FunctionProjection::Unsupported(function) => {
                                function.description.as_str()
                            }
                        }
                    })
                    .collect();

                assert_eq!(
                    projection_names,
                    vec![
                        "function model::r#type::raw_nested has an unsupported identity: src/model.rs names an unusable module component r#type: identifier is malformed: character '#' is not allowed in an identifier",
                        "function model::caf\u{e9}::unicode_nested has an unsupported identity: src/model.rs names an unusable module component caf\u{e9}: identifier is malformed: character '\u{e9}' is not allowed in an identifier",
                        "ordinary",
                    ]
                );
            }

            #[test]
            fn records_methods_on_extended_owners_as_unsupported() {
                let source = "struct R\u{e9}sum\u{e9};\n\
                          impl R\u{e9}sum\u{e9} { fn unicode_owner(&self) {} }\n\
                          struct r#type;\n\
                          impl r#type { fn raw_owner(&self) {} }\n";
                let index = FileIndex::parse(
                    source,
                    RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                    location(),
                    &configuration(),
                )
                .expect("extended owners must become unsupported function projections");

                let projections: Vec<(&str, &str)> = index
                    .raw()
                    .functions()
                    .into_iter()
                    .map(|raw| {
                        let FunctionProjection::Unsupported(function) = index
                            .projection(raw)
                            .expect("every raw method must have one projection")
                        else {
                            panic!("a method on an extended owner must not lift");
                        };
                        (
                            function.description.as_str(),
                            source
                                .get(function.span.clone())
                                .expect("the unsupported span must slice"),
                        )
                    })
                    .collect();

                assert_eq!(
                    projections,
                    vec![
                        (
                            "function model::R\u{e9}sum\u{e9}::unicode_owner has an unsupported identity: src/model.rs names an unusable type path R\u{e9}sum\u{e9}: identifier is malformed: character '\u{e9}' is not allowed in an identifier",
                            "fn unicode_owner(&self) {}",
                        ),
                        (
                            "function model::r#type::raw_owner has an unsupported identity: src/model.rs names an unusable type path r#type: identifier is malformed: character '#' is not allowed in an identifier",
                            "fn raw_owner(&self) {}",
                        ),
                    ]
                );
                assert!(index.functions().is_empty());
            }
        }
    }

    mod activity {
        use super::{Assembly, indexed};
        use crate::model::function::CfgActivity;
        use fixture_harness::source::{CFG_CUSTOM_MODULE, CFG_UNIX_FUNCTION, CFG_WINDOWS_FUNCTION};

        /// The activity of the only function in one assembly.
        fn only(assembly: &Assembly) -> CfgActivity {
            indexed(assembly)
                .functions()
                .first()
                .expect("one function must index")
                .activity
                .clone()
        }

        #[test]
        fn reports_a_satisfied_gate_as_active() {
            assert_eq!(
                only(&Assembly::new().with(CFG_UNIX_FUNCTION)),
                CfgActivity::Active
            );
        }

        #[test]
        fn explains_an_inactive_function_with_its_own_gate() {
            let activity = only(&Assembly::new().with(CFG_WINDOWS_FUNCTION));
            let CfgActivity::Inactive { predicate } = activity else {
                panic!("a false gate must be inactive");
            };
            assert_eq!(predicate.text(), "#[cfg(windows)]");
        }

        #[test]
        fn explains_an_undecidable_function_with_its_inherited_gate() {
            let activity = only(&Assembly::new().with(CFG_CUSTOM_MODULE));
            let CfgActivity::Unsupported { predicate } = activity else {
                panic!("a custom gate must be undecidable");
            };
            assert_eq!(predicate.text(), "#[cfg(has_vendored_ssl)]");
        }
    }

    mod lifted {
        use super::super::{Error, FunctionProjection};
        use super::{Assembly, indexed};
        use fixture_harness::source::{ALPHA_IMPL, TYPE_ITEMS};

        #[test]
        fn relates_every_raw_function_to_its_model_identity() {
            let index = indexed(&Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL));
            for raw in index.raw().functions() {
                let FunctionProjection::Lifted(lifted) = index
                    .projection(raw)
                    .expect("every raw function must project")
                else {
                    panic!("every supported fixture function must lift");
                };
                assert_eq!(lifted.id.key.name.text(), raw.identity.name);
            }
        }

        #[test]
        fn refuses_a_missing_raw_to_projection_correspondence() {
            let index = indexed(&Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL))
                .without_lifted_functions();
            let raw = index
                .raw()
                .functions()
                .into_iter()
                .next()
                .expect("the fixture must report one raw function");

            let error = index
                .projection(raw)
                .expect_err("a missing projection must fail closed");

            assert!(matches!(
                error,
                Error::Correspondence {
                    raw_matches: 1,
                    projected_matches: 0,
                    ..
                }
            ));
        }

        #[test]
        fn refuses_an_ambiguous_raw_to_projection_correspondence() {
            let mut index = indexed(&Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL));
            let duplicate = index
                .functions
                .first()
                .expect("the fixture must lift one function")
                .clone();
            index.functions.push(duplicate);
            let raw = index
                .raw()
                .functions()
                .into_iter()
                .next()
                .expect("the fixture must report one raw function");

            let error = index
                .projection(raw)
                .expect_err("two projections must fail closed");

            assert!(matches!(
                error,
                Error::Correspondence {
                    raw_matches: 1,
                    projected_matches: 2,
                    ..
                }
            ));
        }

        #[test]
        fn exposes_the_indexed_file_and_location() {
            let index = indexed(&Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL));
            assert_eq!(index.file().to_string(), "src/model.rs");
            assert_eq!(index.location().module.to_string(), "model");
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "generated fixtures fail by panicking; the harness reports the message"
)]
mod proptests {
    mod binary_entrypoint_proof {
        mod id {
            use crate::discover::spans::tests::binary;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_each_generated_parser_confirmed_identity(prefix in "\\n{0,8}") {
                    let source = format!("{prefix}fn main() {{}}");
                    let index = binary(&source);
                    let function = index
                        .functions()
                        .first()
                        .expect("one entrypoint must be indexed");
                    let proof = function
                        .entrypoint()
                        .expect("the standard entrypoint must carry proof");

                    prop_assert_eq!(proof.id(), &function.id);
                }
            }
        }
    }

    mod indexed_function {
        mod target {
            use crate::discover::spans::tests::binary;
            use crate::model::function::{Error, Visibility};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn admits_only_generated_root_main_as_entrypoint(as_main in any::<bool>(), value in any::<u8>()) {
                    let name = if as_main { "main" } else { "helper" };
                    let source = format!("fn {name}() {{ let value = {value}; }}");
                    let index = binary(&source);
                    let function = index.functions().first().expect("the function must index");
                    let target = function.target().expect("the parsed function must be admitted");
                    let expected = if as_main {
                        Visibility::BinaryEntrypoint
                    } else {
                        Visibility::PrivateImplementation
                    };

                    prop_assert_eq!(target.visibility(), expected);

                    if as_main {
                        let mut unproved = function.clone();
                        unproved.entrypoint = None;
                        let refused = matches!(unproved.target(), Err(Error::InvalidEntrypoint { .. }));
                        prop_assert!(refused);
                    }
                }
            }
        }

        mod entrypoint {
            use crate::discover::spans::tests::binary;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn classifies_each_generated_binary_free_function(as_main in any::<bool>()) {
                    let name = if as_main { "main" } else { "helper" };
                    let source = format!("fn {name}() {{}}");
                    let index = binary(&source);
                    let function = index
                        .functions()
                        .first()
                        .expect("one binary function must be indexed");

                    prop_assert_eq!(function.entrypoint().is_some(), as_main);
                }
            }
        }
    }

    mod file_index {
        mod parse {
            use super::super::super::{Error, FunctionProjection, exceeds_model_identity_bound};
            use crate::discover::spans::FileIndex;
            use crate::discover::spans::tests::{configuration, location};
            use crate::model::function::{
                self, MAX_IDENTIFIER_BYTES, MAX_PATH_COMPONENTS, MAX_TRAIT_ARGUMENTS,
            };
            use crate::model::repository::RepositoryPath;
            use proptest::prelude::*;

            const MAX_IDENTITY_EXCESS: usize = 8;

            fn identity_too_long(domain: &'static str, limit: usize, length: usize) -> Error {
                Error::Identity {
                    file: RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                    component: "parser-origin identity".to_owned(),
                    source: Box::new(function::Error::TooLong {
                        domain,
                        limit,
                        length,
                    }),
                }
            }

            proptest! {
                #[test]
                fn generated_exact_bounds_classify_only_excess_lengths(
                    (domain, limit) in prop_oneof![
                        Just(("identifier length", MAX_IDENTIFIER_BYTES)),
                        Just(("module path depth", MAX_PATH_COMPONENTS)),
                        Just(("type path depth", MAX_PATH_COMPONENTS)),
                        Just(("trait generic argument count", MAX_TRAIT_ARGUMENTS)),
                    ],
                    excess in 0..=MAX_IDENTITY_EXCESS,
                ) {
                    let length = limit
                        .checked_add(excess)
                        .expect("the generated length must fit");
                    let next = limit
                        .checked_add(1)
                        .expect("the generated next length must fit");
                    let later = limit
                        .checked_add(2)
                        .expect("the generated later length must fit");

                    prop_assert_eq!(
                        exceeds_model_identity_bound(&identity_too_long(domain, limit, length)),
                        excess > 0,
                    );
                    prop_assert!(!exceeds_model_identity_bound(&identity_too_long(
                        "package name length",
                        limit,
                        next,
                    )));
                    prop_assert!(!exceeds_model_identity_bound(&identity_too_long(
                        domain,
                        next,
                        later,
                    )));
                    let span_failure = Error::Span {
                        file: RepositoryPath::parse("src/model.rs")
                            .expect("the path must parse"),
                        span: 0..1,
                    };
                    prop_assert!(!exceeds_model_identity_bound(&span_failure));
                    let malformed_failure = Error::Identity {
                        file: RepositoryPath::parse("src/model.rs")
                            .expect("the path must parse"),
                        component: "parser-origin identity".to_owned(),
                        source: Box::new(function::Error::Malformed {
                            domain: "identifier",
                            detail: "unexpected parser drift".to_owned(),
                        }),
                    };
                    prop_assert!(!exceeds_model_identity_bound(&malformed_failure));
                }

                #[test]
                fn generated_owner_matrix_lifts_supported_and_retains_unsupported_methods(
                    suffix in "[A-Z][A-Za-z0-9]{0,7}",
                ) {
                    let type_name = format!("Type{suffix}");
                    let error_name = format!("Error{suffix}");
                    let source = format!(
                        "fn free{suffix}() {{}}\n\
                         impl {type_name} {{ fn inherent(&self) {{}} }}\n\
                         impl From<process::{error_name}> for {type_name} {{\n\
                             fn from(_: process::{error_name}) -> Self {{ Self }}\n\
                         }}\n\
                         impl From<r#type> for {type_name} {{\n\
                             fn from(_: r#type) -> Self {{ Self }}\n\
                         }}\n\
                         impl Trait for r#type {{ fn raw_trait_type(&self) {{}} }}\n\
                         impl r#type {{ fn raw_inherent(&self) {{}} }}\n"
                    );
                    let index = FileIndex::parse(
                        &source,
                        RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                        location(),
                        &configuration(),
                    )
                    .expect("the generated owner matrix must index");

                    let lifted = index
                        .functions()
                        .iter()
                        .map(|function| function.id.key.qualified())
                        .collect::<Vec<_>>();
                    prop_assert_eq!(
                        lifted,
                        [
                            format!("model::free{suffix}"),
                            format!("model::{type_name}::inherent"),
                            format!(
                                "model::<From<process::{error_name}> for {type_name}>::from"
                            ),
                        ]
                    );
                    let unsupported = index
                        .raw()
                        .functions()
                        .into_iter()
                        .filter(|function| {
                            matches!(
                                index.projection(function),
                                Ok(FunctionProjection::Unsupported(_))
                            )
                        })
                        .count();
                    prop_assert_eq!(unsupported, 3);
                }

                #[test]
                fn generated_raw_functions_have_one_exact_unsupported_projection(
                    suffix in "[a-z0-9_]{0,15}",
                ) {
                    let name = format!("r#generated_{suffix}");
                    let source = format!("fn {name}() {{}}\nfn ordinary() {{}}\n");
                    let index = FileIndex::parse(
                        &source,
                        RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                        location(),
                        &configuration(),
                    )
                    .expect("the generated source must index");
                    let raw = index
                        .raw()
                        .functions()
                        .into_iter()
                        .find(|function| function.identity.name == name)
                        .expect("the raw function must be retained");

                    let projection = index
                        .projection(raw)
                        .expect("the raw function must have one projection");

                    let FunctionProjection::Unsupported(function) = projection else {
                        prop_assert!(false, "a generated raw function must not lift");
                        return Ok(());
                    };
                    let expected = format!("fn {name}() {{}}");
                    prop_assert_eq!(
                        source.get(function.span.clone()),
                        Some(expected.as_str()),
                    );
                    prop_assert!(function.description.contains(&name));
                    prop_assert_eq!(index.functions().len(), 1);
                    let Some(ordinary) = index.functions().first() else {
                        return Err(TestCaseError::fail(
                            "the supported sibling must remain indexed",
                        ));
                    };
                    prop_assert_eq!(ordinary.id.key.name.text(), "ordinary");
                }

                #[test]
                fn generated_overlong_functions_keep_one_exact_skip_and_supported_sibling(
                    excess in 1..=MAX_IDENTITY_EXCESS,
                    suffix in "[a-z0-9_]{0,15}",
                ) {
                    let length = MAX_IDENTIFIER_BYTES
                        .checked_add(excess)
                        .expect("the generated identifier length must fit");
                    let name = "a".repeat(length);
                    let sibling = format!("ordinary_{suffix}");
                    let owned = format!("fn {name}() {{}}");
                    let source = format!("{owned}\nfn {sibling}() {{}}\n");
                    let index = FileIndex::parse(
                        &source,
                        RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                        location(),
                        &configuration(),
                    )
                    .expect("the generated model-bound identity must index");
                    let raw = index
                        .raw()
                        .functions()
                        .into_iter()
                        .find(|function| function.identity.name == name)
                        .expect("the generated model-bound function must remain raw");

                    let projection = index
                        .projection(raw)
                        .expect("the raw function must have one projection");

                    let FunctionProjection::Unsupported(unsupported) = projection else {
                        prop_assert!(false, "a generated model-bound identity must not lift");
                        return Ok(());
                    };
                    prop_assert_eq!(
                        source.get(unsupported.span.clone()),
                        Some(owned.as_str()),
                    );
                    let expected_description = format!(
                        "function model::{name} has an unsupported identity: src/model.rs names an unusable function name {name}: identifier length is {length}, above the limit of {MAX_IDENTIFIER_BYTES}"
                    );
                    prop_assert_eq!(
                        unsupported.description.as_str(),
                        expected_description.as_str(),
                    );
                    prop_assert_eq!(index.functions().len(), 1);
                    let Some(ordinary) = index.functions().first() else {
                        return Err(TestCaseError::fail(
                            "the generated supported sibling must remain indexed",
                        ));
                    };
                    prop_assert_eq!(ordinary.id.key.name.text(), sibling.as_str());
                }
            }
        }
    }
}
