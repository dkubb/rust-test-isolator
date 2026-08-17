//! Model-typed function spans for one located source file
//! (ARCHITECTURE Sections 7.1 and 7.3).
//!
//! The ratified Stage 0.4 index reports a file-local identity: the
//! module path inside the file, the owner, the item name, and the
//! owned byte span covering outer attributes through closing brace.
//! This module lifts that report into the canonical identity of IDEA
//! Section 5.2 by prefixing the file's own module path and naming the
//! Cargo target that compiles it, and it parses every component into
//! the validated model types, so a name, path, or span that the model
//! refuses is a typed discovery refusal rather than a silently
//! truncated identity.
//!
//! The raw index is retained beside the lifted functions because the
//! ratified historical-to-current mapper reads it directly; the lifted
//! functions and [`crate::source::index::Index::functions`] stay in the
//! same order, so a raw function and its model identity always
//! correspond.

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
    ModulePath, Owner, SourceRange, TypePath, Visibility,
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
            Self::Span { .. } => None,
        }
    }
}

/// One indexed function with its canonical identity, the source it
/// occupies, and the evidence discovery reads.
#[expect(
    clippy::exhaustive_structs,
    reason = "the lifted record is closed by ARCHITECTURE Section 4.2: a new field must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

/// One parsed source file: its raw index and its lifted functions.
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
}

impl FileIndex {
    /// Parses and lifts one located source file.
    ///
    /// # Errors
    ///
    /// Returns an error when the file does not parse, a configuration
    /// gate cannot be evaluated, or a reported identity or span lies
    /// outside the validated model.
    #[inline]
    pub fn parse(
        source: &str,
        file: RepositoryPath,
        location: Location,
        configuration: &Configuration,
    ) -> Result<Self, Error> {
        let raw = Index::parse(source, configuration).map_err(|failure| Error::Index {
            file: file.clone(),
            source: failure,
        })?;
        let mut functions = Vec::new();
        for function in raw.functions() {
            functions.push(lift(function, source, &file, &location)?);
        }
        Ok(Self {
            file,
            location,
            raw,
            functions,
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

    /// The lifted function carrying one raw index entry, matched by
    /// the owned span the raw index reported.
    #[inline]
    #[must_use]
    pub fn lifted(&self, raw: &Function) -> Option<&IndexedFunction> {
        self.functions
            .iter()
            .find(|function| function.span == raw.span)
    }

    /// Removes the lifted side of the raw-to-model correspondence for
    /// fail-closed invariant testing.
    #[cfg(test)]
    pub(crate) fn without_lifted_functions(mut self) -> Self {
        self.functions.clear();
        self
    }
}

/// Lifts one raw indexed function into model identity.
fn lift(
    function: &Function,
    source: &str,
    file: &RepositoryPath,
    location: &Location,
) -> Result<IndexedFunction, Error> {
    let key = FunctionKey {
        target: location.target.clone(),
        module_path: module_path(&location.module, &function.identity.module_path, file)?,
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
            trait_path: type_path(trait_name, file)?,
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
    fn configuration() -> Configuration {
        Configuration::new(&["unix"], &[], &[]).expect("the configuration must build")
    }

    /// The location of `src/model.rs` in the `alpha` library.
    fn location() -> Location {
        Location {
            target: CargoTarget {
                package: PackageName::parse("alpha").expect("the package must parse"),
                name: TargetName::parse("alpha").expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module: ModulePath::parse("model").expect("the module must parse"),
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
        use super::super::{Error, module_path, owner, source_range, target};
        use super::{Function, Owner, file, function, identity, lift, location};
        use crate::discover::activity;
        use crate::failure::FailureClass;
        use crate::model::function::{Identifier, MAX_PATH_COMPONENTS, ModulePath};
        use crate::source::config::Activity;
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
            ];
            for error in errors {
                let sourced = !matches!(error, Error::Span { .. });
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

    mod parse {
        use super::super::FileIndex;
        use super::{Assembly, configuration, indexed, location, qualified};
        use crate::model::function::{ExplicitInputs, FunctionKind, Visibility};
        use crate::model::repository::RepositoryPath;
        use fixture_harness::source::{
            ALPHA_IMPL, FREE_FUNCTION, GENERIC_FUNCTION, NESTED_MODULE, SPEAK_IMPL, TEST_MODULE,
            TYPE_ITEMS,
        };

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
            let span = usize::try_from(function.id.span.start()).expect("the start must convert")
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
        fn keeps_a_generic_signature_in_one_owned_span() {
            let assembly = Assembly::new().with(GENERIC_FUNCTION);
            let text = assembly.text();
            let index = indexed(&assembly);
            let function = index.functions().first().expect("one function must index");
            let span = usize::try_from(function.id.span.start()).expect("the start must convert")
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
        fn refuses_a_raw_function_identifier() {
            let error = FileIndex::parse(
                "fn r#type() {}",
                RepositoryPath::parse("src/model.rs").expect("the path must parse"),
                location(),
                &configuration(),
            )
            .expect_err("a raw identifier must refuse model lifting");
            assert!(error.to_string().contains("unusable function name"));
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
        use super::{Assembly, indexed};
        use fixture_harness::source::{ALPHA_IMPL, TYPE_ITEMS};

        #[test]
        fn relates_every_raw_function_to_its_model_identity() {
            let index = indexed(&Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL));
            for raw in index.raw().functions() {
                let lifted = index.lifted(raw).expect("every raw function must lift");
                assert_eq!(lifted.id.key.name.text(), raw.identity.name);
            }
        }

        #[test]
        fn exposes_the_indexed_file_and_location() {
            let index = indexed(&Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL));
            assert_eq!(index.file().to_string(), "src/model.rs");
            assert_eq!(index.location().module.to_string(), "model");
        }
    }
}
