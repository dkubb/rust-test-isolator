//! Owned byte spans, classification, and structured identity
//! (ARCHITECTURE Sections 7.1 and 7.3).
//!
//! Parsing uses `syn` with span locations: an item's joined token
//! span yields its exact byte range, and for function-shaped items
//! that range covers outer attributes (including documentation
//! comments), qualifiers, generic parameters, signature, where
//! clause, and body. The index classifies every construct rather
//! than discarding it: functions carry structured identity and
//! configuration activity, while test modules, module-level
//! production items, and macro ranges are recorded for the explicit
//! ignore-or-refuse decisions of ARCHITECTURE Section 7.3. Byte
//! ranges are checked projections; the structured identity is
//! canonical (IDEA Section 5.2).

#![expect(
    clippy::implicit_return,
    reason = "the index uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible walking is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the pipeline from parsed file to classified entry"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "syn's item enums are non-exhaustive; unmatched kinds classify as refusals by design"
)]
#![expect(
    clippy::single_call_fn,
    reason = "the walker factors one helper per classification concern for readability"
)]

use crate::source::config::{self, Activity, Configuration, attribute_activity};
use core::error;
use core::fmt;
use core::ops::Range;
use proc_macro2::Span;
use syn::spanned::Spanned as _;
use syn::{
    GenericArgument, ImplItem, Item, ItemImpl, ItemMod, Meta, PathArguments, Type, Visibility,
};

/// One failure while indexing a source file.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the indexing failure set is closed by this module's contract: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The source text did not parse as a Rust file.
    Parse {
        /// The parser's rendered message.
        message: String,
    },
    /// A configuration gate could not be evaluated completely.
    Gate {
        /// The underlying evaluation failure.
        source: config::Error,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { message } => {
                write!(f, "source file did not parse: {message}")
            }
            Self::Gate { source } => {
                write!(f, "configuration gate refused: {source}")
            }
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
            Self::Parse { .. } => None,
            Self::Gate { source } => Some(source),
        }
    }
}

impl From<config::Error> for Error {
    #[inline]
    fn from(source: config::Error) -> Self {
        Self::Gate { source }
    }
}

/// The owner a function hangs from, part of its canonical identity.
#[expect(
    clippy::exhaustive_enums,
    reason = "the supported owner set is closed by the spike: extending it must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// A free function directly inside its module.
    Free,
    /// A method inside an inherent impl block.
    Inherent {
        /// The rendered path text of the implemented type.
        type_name: String,
    },
    /// A method inside a trait impl block.
    Trait {
        /// The rendered path text of the implemented trait.
        trait_name: String,
        /// The rendered path text of the implementing type.
        type_name: String,
    },
}

/// Whether a parsed signature accepts an explicit runtime input.
#[expect(
    clippy::exhaustive_enums,
    reason = "syn reports either an empty or non-empty signature input list"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplicitInputs {
    /// The signature has no receiver and no value parameter.
    None,
    /// The signature has at least one receiver or value parameter.
    Present,
}

impl ExplicitInputs {
    /// Classifies one parsed signature input list.
    #[inline]
    #[must_use]
    const fn from_empty(empty: bool) -> Self {
        if empty { Self::None } else { Self::Present }
    }
}

/// The combined configuration gate of one item, with the byte span of
/// the attribute that would decide a non-active outcome.
///
/// Both candidate spans are carried, because the deciding attribute
/// depends on the combined result: an item gated both false and
/// undecidably is inactive, and its inactive gate is the honest
/// evidence, while an item that is merely undecidable is explained by
/// its undecidable gate.
#[expect(
    clippy::exhaustive_structs,
    reason = "a gate is exactly its outcome and the two candidate evidence spans: a new field must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    /// The combined three-valued outcome.
    pub activity: Activity,
    /// The first gate proven false.
    pub inactive: Option<Range<usize>>,
    /// The first gate that could not be decided.
    pub unknown: Option<Range<usize>>,
}

impl Gate {
    /// The gate of an item that carries no configuration attribute.
    #[inline]
    #[must_use]
    pub const fn active() -> Self {
        Self {
            activity: Activity::Active,
            inactive: None,
            unknown: None,
        }
    }

    /// The combination of an ancestor gate with an item's own gate.
    #[inline]
    #[must_use]
    pub fn and(self, other: Self) -> Self {
        Self {
            activity: self.activity.and(other.activity),
            inactive: self.inactive.or(other.inactive),
            unknown: self.unknown.or(other.unknown),
        }
    }

    /// The byte span of the attribute that decided a non-active
    /// outcome, or `None` when the item is active.
    #[inline]
    #[must_use]
    pub const fn evidence(&self) -> Option<&Range<usize>> {
        match self.activity {
            Activity::Active => None,
            Activity::Inactive => self.inactive.as_ref(),
            Activity::Unknown => self.unknown.as_ref(),
        }
    }
}

/// The combined gate of one item's attribute list.
///
/// # Errors
///
/// Returns an error when a gate's tokens do not parse or its predicate
/// shape is outside the supported matrix.
#[inline]
pub fn attributes_gate(
    attributes: &[syn::Attribute],
    configuration: &Configuration,
) -> Result<Gate, Error> {
    let mut combined = Gate::active();
    for attribute in attributes {
        let activity = attribute_activity(attribute, configuration)?;
        let span = attribute.span().byte_range();
        combined = combined.and(Gate {
            activity,
            inactive: matches!(activity, Activity::Inactive).then(|| span.clone()),
            unknown: matches!(activity, Activity::Unknown).then_some(span),
        });
    }
    Ok(combined)
}

/// Whether one item's own visibility qualifier exposes it beyond the
/// module that declares it.
///
/// This is the item's own qualifier, not a reachability proof: a `pub`
/// item inside a private module is exported here and is narrowed later
/// by the module chain. A trait-implementation method carries no
/// qualifier of its own, because its exposure is the trait's, so it is
/// recorded as exported.
#[expect(
    clippy::exhaustive_enums,
    reason = "an item either carries an exposing qualifier or does not: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exposure {
    /// The item carries a visibility qualifier, so it is reachable
    /// outside its own module.
    Exported,
    /// The item carries no qualifier, so it is private to its module.
    Local,
}

/// The canonical structured identity of one function: module path,
/// owner, and item name. Display strings and locations are checked
/// projections of this identity, never the identity itself.
#[expect(
    clippy::exhaustive_structs,
    reason = "the identity components are closed by IDEA Section 5.2: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The logical module path from the file root.
    pub module_path: Vec<String>,
    /// The owner the function hangs from.
    pub owner: Owner,
    /// The function's item name.
    pub name: String,
}

impl Identity {
    /// The owner-qualified display projection: module segments, an
    /// owner segment for methods (`Type` or `<Trait for Type>`), and
    /// the item name, joined with `::`. Same-named methods on
    /// different owners therefore render distinctly.
    #[inline]
    #[must_use]
    pub fn qualified(&self) -> String {
        let mut segments: Vec<String> = self.module_path.clone();
        match &self.owner {
            Owner::Free => {}
            Owner::Inherent { type_name } => segments.push(type_name.clone()),
            Owner::Trait {
                trait_name,
                type_name,
            } => segments.push(format!("<{trait_name} for {type_name}>")),
        }
        segments.push(self.name.clone());
        segments.join("::")
    }

    /// Whether any identity component uses Rust syntax outside the
    /// model's exact ASCII, non-raw identifier projection.
    ///
    /// The source index only constructs identities after `syn` has
    /// parsed the file, so these spellings are valid Rust identifiers.
    /// This classification deliberately retains their exact source
    /// spelling instead of normalizing it into a different model key.
    #[inline]
    #[must_use]
    pub fn has_extended_identifier(&self) -> bool {
        self.module_path
            .iter()
            .any(|component| has_extended_identifier(component))
            || match &self.owner {
                Owner::Free => false,
                Owner::Inherent { type_name } => has_extended_identifier(type_name),
                Owner::Trait {
                    trait_name,
                    type_name,
                } => {
                    has_extended_trait_identifier(trait_name) || has_extended_identifier(type_name)
                }
            }
            || has_extended_identifier(&self.name)
    }
}

/// One discovered function with its owned byte span and activity.
#[expect(
    clippy::exhaustive_structs,
    reason = "the discovery record is closed by ARCHITECTURE Section 7.3: a new field must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Function {
    /// The canonical structured identity.
    pub identity: Identity,
    /// The owned byte span: outer attributes through closing brace.
    pub span: Range<usize>,
    /// The one-based line the owned span starts on; corroborating
    /// evidence only, never identity.
    pub line: usize,
    /// The configuration activity combined over the function's own
    /// and ancestor gates.
    pub activity: Activity,
    /// The byte span of the attribute that decided a non-active
    /// outcome, for refusal evidence.
    pub evidence: Option<Range<usize>>,
    /// Whether the item's own qualifier exposes it beyond its module.
    pub exposure: Exposure,
    /// Whether the signature accepts an explicit runtime input.
    pub explicit_inputs: ExplicitInputs,
}

/// One classified source range of ARCHITECTURE Section 7.3. Bytes
/// outside every entry are parser-confirmed trivia: a successful
/// parse puts every non-trivia byte inside some item's token span.
#[expect(
    clippy::exhaustive_enums,
    reason = "the classification set is closed by ARCHITECTURE Section 7.3: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A production function-owned range.
    Function(Function),
    /// A conventional gated test-module range, explicitly ignorable.
    TestModule {
        /// The module's full byte span.
        span: Range<usize>,
    },
    /// The identifier token of an inline module declaration.
    ///
    /// The range is deliberately only the identifier: using the
    /// enclosing module span would overlap every child function and
    /// incorrectly classify a child-only change as a module change.
    ModuleIdentity {
        /// The exact identifier-token byte span.
        span: Range<usize>,
        /// A rendered description retaining the source spelling.
        description: String,
    },
    /// A module-level production range: constants, types, imports,
    /// trait definitions, inner attributes, and every other non-
    /// function item. These fail closed (blocker 3).
    ModuleLevel {
        /// The item's full byte span.
        span: Range<usize>,
        /// A rendered description of the refused construct.
        description: String,
    },
    /// A macro definition or invocation range; expansion output is
    /// invisible to source parsing, so these fail closed.
    Macro {
        /// The item's full byte span.
        span: Range<usize>,
    },
}

/// The classified index of one source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    /// Every classified range in source order of discovery.
    entries: Vec<Entry>,
}

impl Index {
    /// Parses one source file and classifies every construct against
    /// the validated configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the text does not parse as a Rust file
    /// or a configuration gate cannot be evaluated completely.
    #[inline]
    pub fn parse(source: &str, configuration: &Configuration) -> Result<Self, Error> {
        let file = syn::parse_file(source).map_err(|failure| Error::Parse {
            message: failure.to_string(),
        })?;
        let mut entries = Vec::new();
        for attribute in &file.attrs {
            entries.push(Entry::ModuleLevel {
                span: attribute.span().byte_range(),
                description: "inner attribute".to_owned(),
            });
        }
        walk_items(
            &file.items,
            &[],
            &Gate::active(),
            configuration,
            &mut entries,
        )?;
        Ok(Self { entries })
    }

    /// Every classified range in discovery order.
    #[inline]
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Every discovered function in discovery order.
    #[inline]
    #[must_use]
    pub fn functions(&self) -> Vec<&Function> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Function(function) => Some(function),
                Entry::TestModule { .. }
                | Entry::ModuleIdentity { .. }
                | Entry::ModuleLevel { .. }
                | Entry::Macro { .. } => None,
            })
            .collect()
    }
}

/// Walks one item list, classifying every item.
fn walk_items(
    items: &[Item],
    module_path: &[String],
    ancestors: &Gate,
    configuration: &Configuration,
    entries: &mut Vec<Entry>,
) -> Result<(), Error> {
    for item in items {
        walk_item(item, module_path, ancestors, configuration, entries)?;
    }
    Ok(())
}

/// Classifies one item, recursing into inline modules and impls.
fn walk_item(
    item: &Item,
    module_path: &[String],
    ancestors: &Gate,
    configuration: &Configuration,
    entries: &mut Vec<Entry>,
) -> Result<(), Error> {
    match item {
        Item::Fn(function) => {
            let gate = ancestors
                .clone()
                .and(attributes_gate(&function.attrs, configuration)?);
            let span: Span = function.span();
            entries.push(Entry::Function(Function {
                identity: Identity {
                    module_path: module_path.to_vec(),
                    owner: Owner::Free,
                    name: function.sig.ident.to_string(),
                },
                span: span.byte_range(),
                line: span.start().line,
                activity: gate.activity,
                evidence: gate.evidence().cloned(),
                exposure: exposure_of(&function.vis),
                explicit_inputs: ExplicitInputs::from_empty(function.sig.inputs.is_empty()),
            }));
            Ok(())
        }
        Item::Mod(module) => walk_module(module, module_path, ancestors, configuration, entries),
        Item::Impl(block) => walk_impl(block, module_path, ancestors, configuration, entries),
        Item::Macro(invocation) => {
            entries.push(Entry::Macro {
                span: invocation.span().byte_range(),
            });
            Ok(())
        }
        other => {
            entries.push(Entry::ModuleLevel {
                span: other.span().byte_range(),
                description: item_kind(other).to_owned(),
            });
            Ok(())
        }
    }
}

/// Classifies one module: conventional test modules are recorded
/// whole, inline modules are entered with an extended path and
/// inherited gates, and out-of-file declarations fail closed.
fn walk_module(
    module: &ItemMod,
    module_path: &[String],
    ancestors: &Gate,
    configuration: &Configuration,
    entries: &mut Vec<Entry>,
) -> Result<(), Error> {
    if is_test_module(module) {
        entries.push(Entry::TestModule {
            span: module.span().byte_range(),
        });
        return Ok(());
    }
    if let Some((_, items)) = &module.content {
        let gate = ancestors
            .clone()
            .and(attributes_gate(&module.attrs, configuration)?);
        let mut extended = module_path.to_vec();
        extended.push(module.ident.to_string());
        entries.push(Entry::ModuleIdentity {
            span: module.ident.span().byte_range(),
            description: format!("inline module {} declaration", module.ident),
        });
        walk_items(items, &extended, &gate, configuration, entries)
    } else {
        entries.push(Entry::ModuleLevel {
            span: module.span().byte_range(),
            description: "out-of-file module declaration".to_owned(),
        });
        Ok(())
    }
}

/// Classifies one impl block: methods become functions with owner
/// identity, other associated items and unsupported owner shapes
/// fail closed.
fn walk_impl(
    block: &ItemImpl,
    module_path: &[String],
    ancestors: &Gate,
    configuration: &Configuration,
    entries: &mut Vec<Entry>,
) -> Result<(), Error> {
    let Some(type_name) = type_path_text(&block.self_ty) else {
        entries.push(Entry::ModuleLevel {
            span: block.span().byte_range(),
            description: "impl block with an unsupported self type".to_owned(),
        });
        return Ok(());
    };
    if block.modifiers.polarity.is_some() {
        entries.push(Entry::ModuleLevel {
            span: block.span().byte_range(),
            description: "negative impl block".to_owned(),
        });
        return Ok(());
    }
    let owner = match &block.trait_ {
        None => Owner::Inherent { type_name },
        Some((path, _)) => {
            let Some(trait_name) = trait_path_text(path) else {
                entries.push(Entry::ModuleLevel {
                    span: block.span().byte_range(),
                    description: "impl block with an unsupported trait path".to_owned(),
                });
                return Ok(());
            };
            Owner::Trait {
                trait_name,
                type_name,
            }
        }
    };
    let block_gate = ancestors
        .clone()
        .and(attributes_gate(&block.attrs, configuration)?);
    for associated in &block.items {
        match associated {
            ImplItem::Fn(method) => {
                let gate = block_gate
                    .clone()
                    .and(attributes_gate(&method.attrs, configuration)?);
                let span = method.span();
                entries.push(Entry::Function(Function {
                    identity: Identity {
                        module_path: module_path.to_vec(),
                        owner: owner.clone(),
                        name: method.sig.ident.to_string(),
                    },
                    span: span.byte_range(),
                    line: span.start().line,
                    activity: gate.activity,
                    evidence: gate.evidence().cloned(),
                    exposure: if block.trait_.is_some() {
                        Exposure::Exported
                    } else {
                        exposure_of(&method.vis)
                    },
                    explicit_inputs: ExplicitInputs::from_empty(method.sig.inputs.is_empty()),
                }));
            }
            ImplItem::Macro(invocation) => {
                entries.push(Entry::Macro {
                    span: invocation.span().byte_range(),
                });
            }
            other => {
                entries.push(Entry::ModuleLevel {
                    span: other.span().byte_range(),
                    description: "associated non-function item".to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// The exposure one visibility qualifier records.
const fn exposure_of(visibility: &Visibility) -> Exposure {
    if matches!(*visibility, Visibility::Inherited) {
        Exposure::Local
    } else {
        Exposure::Exported
    }
}

/// Whether a module is the conventional gated test module: it
/// carries an exact `#[cfg(test)]` gate.
fn is_test_module(module: &ItemMod) -> bool {
    module.attrs.iter().any(|attribute| {
        attribute.path().is_ident("cfg")
            && matches!(
                attribute.parse_args::<Meta>(),
                Ok(Meta::Path(path)) if path.is_ident("test")
            )
    })
}

/// The rendered identifier text of a path, ignoring generic arguments.
fn path_text(path: &syn::Path) -> String {
    path.segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<String>>()
        .join("::")
}

/// The canonical text of one supported trait path.
///
/// Generic arguments are retained when each is a non-generic type path. Other
/// valid Rust argument forms remain outside the exact identity grammar and
/// make their impl block non-targeting.
fn trait_path_text(path: &syn::Path) -> Option<String> {
    let mut rendered = Vec::with_capacity(path.segments.len());
    for segment in &path.segments {
        let arguments = match &segment.arguments {
            PathArguments::None => String::new(),
            PathArguments::AngleBracketed(arguments) => {
                let rendered_arguments = arguments
                    .args
                    .iter()
                    .map(|generic_argument| match generic_argument {
                        GenericArgument::Type(Type::Path(type_argument))
                            if type_argument.qself.is_none()
                                && type_argument.path.segments.iter().all(|path_segment| {
                                    matches!(path_segment.arguments, PathArguments::None)
                                }) =>
                        {
                            Some(path_text(&type_argument.path))
                        }
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?;
                format!("<{}>", rendered_arguments.join(","))
            }
            PathArguments::Parenthesized(_) => return None,
        };
        rendered.push(format!("{}{arguments}", segment.ident));
    }
    Some(rendered.join("::"))
}

/// Whether a `::`-separated parser-origin path contains a raw or
/// non-ASCII Rust identifier.
fn has_extended_identifier(text: &str) -> bool {
    text.split("::")
        .any(|component| component.starts_with("r#") || !component.is_ascii())
}

/// Whether one canonical trait path contains a raw or non-ASCII identifier.
fn has_extended_trait_identifier(text: &str) -> bool {
    text.split([':', '<', '>', ','])
        .filter(|component| !component.is_empty())
        .any(|component| component.starts_with("r#") || !component.is_ascii())
}

/// The rendered path text of a self type, or `None` for non-path
/// self types, which are outside the supported owner shapes.
fn type_path_text(self_type: &Type) -> Option<String> {
    match self_type {
        Type::Path(type_path) => Some(path_text(&type_path.path)),
        _ => None,
    }
}

/// A stable description of a refused module-level item kind.
const fn item_kind(item: &Item) -> &'static str {
    match item {
        Item::Const(_) => "constant",
        Item::Enum(_) => "enum definition",
        Item::ExternCrate(_) => "extern crate declaration",
        Item::ForeignMod(_) => "foreign module",
        Item::Static(_) => "static item",
        Item::Struct(_) => "struct definition",
        Item::Trait(_) => "trait definition",
        Item::TraitAlias(_) => "trait alias",
        Item::Type(_) => "type alias",
        Item::Union(_) => "union definition",
        Item::Use(_) => "import",
        _ => "unsupported item",
    }
}

#[cfg(test)]
/// Index evidence tests: the owned-span, identity, classification,
/// and activity matrix of PLAN Stage 0.4, grouped by contract
/// function. Every span claim is checked by slicing the assembled
/// source at the reported byte range and comparing the exact text.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the index documents them"
)]
#[expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
mod tests {
    use super::{Function, Index};
    use crate::source::config::Configuration;
    use fixture_harness::source::Assembly;

    /// A validated unix-like evaluation set with one enabled feature.
    fn unix_configuration() -> Configuration {
        Configuration::new(
            &["unix", "debug_assertions"],
            &[("target_os", "linux"), ("target_family", "unix")],
            &["default", "extra"],
        )
        .expect("the built-in fixture set must validate")
    }

    /// Parses an assembly under the unix fixture configuration.
    fn parse(assembly: &Assembly) -> (String, Index) {
        let text = assembly.text();
        let index = Index::parse(&text, &unix_configuration()).expect("the fixture must index");
        (text, index)
    }

    /// The single indexed function with the given qualified projection.
    fn function<'index>(index: &'index Index, qualified: &str) -> &'index Function {
        let mut matches = index
            .functions()
            .into_iter()
            .filter(|candidate| candidate.identity.qualified() == qualified);
        let found = matches
            .next()
            .expect("the queried function must be indexed");
        assert!(
            matches.next().is_none(),
            "the queried function must be unique"
        );
        found
    }

    /// The exact source text a function's owned span covers.
    fn owned_text<'text>(text: &'text str, found: &Function) -> &'text str {
        text.get(found.span.clone())
            .expect("the owned span must lie inside the source text")
    }

    mod index {
        mod parse {
            use super::super::super::{Activity, Entry, Error, ExplicitInputs, Owner};
            use super::super::{Assembly, Index, function, owned_text, parse, unix_configuration};
            use crate::source::config::{self, Configuration};
            use crate::source::index::trait_path_text;
            use fixture_harness::source::{
                ALPHA_IMPL, BETA_IMPL, CFG_ANY_UNKNOWN_FUNCTION, CFG_ATTR_CUSTOM_FUNCTION,
                CFG_ATTR_FUNCTION, CFG_CUSTOM_FUNCTION, CFG_CUSTOM_MODULE, CFG_FEATURE_FUNCTION,
                CFG_MODULE, CFG_TREE_FUNCTION, CFG_TWINS, CFG_UNIX_FUNCTION, CFG_WINDOWS_FUNCTION,
                FREE_FUNCTION, GENERIC_FUNCTION, INNER_ATTRIBUTES, LINE_COMMENT, MACRO_DEFINITION,
                MACRO_INVOCATION, MODULE_ITEMS, NESTED_MODULE, SPEAK_IMPL, TEST_MODULE, TYPE_ITEMS,
            };

            #[test]
            fn a_free_function_owns_attributes_through_body_exactly() {
                let assembly = Assembly::new().with(LINE_COMMENT).with(FREE_FUNCTION);
                let (text, index) = parse(&assembly);
                let found = function(&index, "double");
                assert_eq!(owned_text(&text, found), FREE_FUNCTION);
                assert_eq!(
                    Some(found.span.clone()),
                    assembly.span_of(1),
                    "the owned span must equal the snippet's assembled span"
                );
            }

            #[test]
            fn a_free_function_records_its_starting_line_as_corroboration() {
                let assembly = Assembly::new().with(LINE_COMMENT).with(FREE_FUNCTION);
                let (_text, index) = parse(&assembly);
                assert_eq!(function(&index, "double").line, 3);
            }

            #[test]
            fn a_free_function_with_a_value_parameter_has_explicit_inputs() {
                let (_text, index) = parse(&Assembly::new().with(FREE_FUNCTION));

                assert_eq!(
                    function(&index, "double").explicit_inputs,
                    ExplicitInputs::Present
                );
            }

            #[test]
            fn a_free_function_without_parameters_has_no_explicit_inputs() {
                let (_text, index) = parse(&Assembly::new().with(CFG_UNIX_FUNCTION));

                assert_eq!(
                    function(&index, "when_unix").explicit_inputs,
                    ExplicitInputs::None
                );
            }

            #[test]
            fn a_generic_function_owns_generics_where_clause_and_body() {
                let assembly = Assembly::new().with(GENERIC_FUNCTION);
                let (text, index) = parse(&assembly);
                let owned = owned_text(&text, function(&index, "describe"));
                assert_eq!(owned, GENERIC_FUNCTION);
                assert!(owned.contains("<T>"), "generics must be owned");
                assert!(
                    owned.contains("where\n    T: core::fmt::Debug,"),
                    "the where clause must be owned"
                );
            }

            #[test]
            fn an_inherent_method_owns_attributes_through_body_exactly() {
                let assembly = Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL);
                let (text, index) = parse(&assembly);
                let found = function(&index, "Alpha::name");
                assert_eq!(
                    owned_text(&text, found),
                    "/// Names the alpha.\n    #[must_use]\n    pub fn name(&self) -> &'static str {\n        \"alpha\"\n    }"
                );
                assert_eq!(
                    found.identity.owner,
                    Owner::Inherent {
                        type_name: "Alpha".to_owned()
                    }
                );
                assert_eq!(found.explicit_inputs, ExplicitInputs::Present);
            }

            #[test]
            fn an_associated_function_without_parameters_has_no_explicit_inputs() {
                const STATIC_IMPL: &str =
                    "struct Static;\nimpl Static { pub fn build() -> Self { Self } }";
                let (_text, index) = parse(&Assembly::new().with(STATIC_IMPL));

                assert_eq!(
                    function(&index, "Static::build").explicit_inputs,
                    ExplicitInputs::None
                );
            }

            #[test]
            fn a_private_helper_method_is_indexed_with_its_owner() {
                let assembly = Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL);
                let (text, index) = parse(&assembly);
                assert_eq!(
                    owned_text(&text, function(&index, "Alpha::helper")),
                    "fn helper(&self) -> u8 {\n        1\n    }"
                );
            }

            #[test]
            fn same_named_methods_have_distinct_owner_identities() {
                let assembly = Assembly::new()
                    .with(TYPE_ITEMS)
                    .with(ALPHA_IMPL)
                    .with(BETA_IMPL);
                let (text, index) = parse(&assembly);
                let alpha = function(&index, "Alpha::name");
                let beta = function(&index, "Beta::name");
                assert_ne!(alpha.identity, beta.identity);
                assert!(owned_text(&text, alpha).contains("\"alpha\""));
                assert!(owned_text(&text, beta).contains("\"beta\""));
            }

            #[test]
            fn a_trait_impl_method_carries_trait_and_type_identity() {
                let assembly = Assembly::new().with(TYPE_ITEMS).with(SPEAK_IMPL);
                let (text, index) = parse(&assembly);
                let found = function(&index, "<Speak for Alpha>::speak");
                assert_eq!(
                    found.identity.owner,
                    Owner::Trait {
                        trait_name: "Speak".to_owned(),
                        type_name: "Alpha".to_owned()
                    }
                );
                assert_eq!(
                    owned_text(&text, found),
                    "fn speak(&self) -> String {\n        String::from(\"alpha\")\n    }"
                );
            }

            #[test]
            fn trait_impl_methods_retain_simple_argument_paths() {
                let source = "mod process { pub struct Error; }\n\
                          mod selection { pub struct Error; }\n\
                          pub struct Failure;\n\
                          impl From<process::Error> for Failure {\n\
                              fn from(_: process::Error) -> Self { Self }\n\
                          }\n\
                          impl From<selection::Error> for Failure {\n\
                              fn from(_: selection::Error) -> Self { Self }\n\
                          }\n";

                let index = Index::parse(source, &unix_configuration())
                    .expect("simple trait arguments must index");
                let identities = index
                    .functions()
                    .into_iter()
                    .map(|function| function.identity.qualified())
                    .collect::<Vec<_>>();

                assert_eq!(
                    identities,
                    [
                        "<From<process::Error> for Failure>::from",
                        "<From<selection::Error> for Failure>::from",
                    ]
                );
            }

            #[test]
            fn nested_trait_arguments_are_non_targeting() {
                let source = "pub struct Failure;\n\
                          impl From<Vec<u8>> for Failure {\n\
                              fn from(_: Vec<u8>) -> Self { Self }\n\
                          }\n";

                let index = Index::parse(source, &unix_configuration())
                    .expect("a valid unsupported identity must still index");
                let descriptions = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::ModuleLevel { description, .. } => Some(description.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();

                assert_eq!(index.functions().len(), 0);
                assert_eq!(
                    descriptions,
                    [
                        "struct definition",
                        "impl block with an unsupported trait path"
                    ]
                );
            }

            #[test]
            fn parenthesized_trait_arguments_are_non_targeting() {
                let parsed = syn::parse_str::<syn::TypeParamBound>("Fn()")
                    .expect("the parenthesized trait bound must parse");
                assert!(matches!(&parsed, syn::TypeParamBound::Trait(_)));
                let syn::TypeParamBound::Trait(trait_bound) = parsed else {
                    return;
                };

                assert_eq!(trait_path_text(&trait_bound.path), None);
            }

            #[test]
            fn qualified_self_trait_arguments_are_non_targeting() {
                let parsed =
                    syn::parse_str::<syn::TypeParamBound>("From<<Type as Trait>::Associated>")
                        .expect("the qualified-self trait bound must parse");
                assert!(matches!(&parsed, syn::TypeParamBound::Trait(_)));
                let syn::TypeParamBound::Trait(trait_bound) = parsed else {
                    return;
                };

                assert_eq!(trait_path_text(&trait_bound.path), None);
            }

            #[test]
            fn a_nested_module_extends_the_identity_path() {
                let assembly = Assembly::new().with(NESTED_MODULE);
                let (text, index) = parse(&assembly);
                let found = function(&index, "outer::inner::deep");
                assert_eq!(
                    found.identity.module_path,
                    vec!["outer".to_owned(), "inner".to_owned()]
                );
                assert_eq!(
                    owned_text(&text, found),
                    "/// Waves from deep inside.\n        pub fn deep() -> u8 {\n            3\n        }"
                );
            }

            #[test]
            fn parser_origin_identities_retain_extended_spelling() {
                let source = "fn ordinary() {}\nfn r#type() {}\nfn caf\u{e9}() {}\n\
                          mod r#mod { fn nested() {} }\n\
                          struct R\u{e9}sum\u{e9}; impl R\u{e9}sum\u{e9} { fn method(&self) {} }\n\
                          struct r#type; impl r#type { fn raw_method(&self) {} }\n";
                let index =
                    Index::parse(source, &unix_configuration()).expect("valid Rust must index");

                let identities: Vec<(String, bool)> = index
                    .functions()
                    .iter()
                    .map(|found| {
                        (
                            found.identity.qualified(),
                            found.identity.has_extended_identifier(),
                        )
                    })
                    .collect();

                assert_eq!(
                    identities,
                    vec![
                        ("ordinary".to_owned(), false),
                        ("r#type".to_owned(), true),
                        ("caf\u{e9}".to_owned(), true),
                        ("r#mod::nested".to_owned(), true),
                        ("R\u{e9}sum\u{e9}::method".to_owned(), true),
                        ("r#type::raw_method".to_owned(), true),
                    ]
                );
            }

            #[test]
            fn inline_module_identifier_entries_retain_exact_tokens_and_spans() {
                let source = "mod ordinary { fn one() {} }\n\
                          mod r#type { fn two() {} }\n\
                          mod caf\u{e9} { fn three() {} }\n";
                let index =
                    Index::parse(source, &unix_configuration()).expect("valid modules must index");

                let identities: Vec<(&str, &str)> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::ModuleIdentity { span, description } => Some((
                            description.as_str(),
                            source.get(span.clone()).expect("the span must slice"),
                        )),
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleLevel { .. }
                        | Entry::Macro { .. } => None,
                    })
                    .collect();

                assert_eq!(
                    identities,
                    vec![
                        ("inline module ordinary declaration", "ordinary"),
                        ("inline module r#type declaration", "r#type"),
                        ("inline module caf\u{e9} declaration", "caf\u{e9}",),
                    ]
                );
            }

            #[test]
            fn macro_definitions_and_invocations_classify_as_macro_ranges() {
                let assembly = Assembly::new()
                    .with(MACRO_DEFINITION)
                    .with(MACRO_INVOCATION);
                let (text, index) = parse(&assembly);
                let spans: Vec<&str> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::Macro { span } => text.get(span.clone()),
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleIdentity { .. }
                        | Entry::ModuleLevel { .. } => None,
                    })
                    .collect();
                assert_eq!(spans, vec![MACRO_DEFINITION, MACRO_INVOCATION]);
            }

            #[test]
            fn a_macro_generated_function_is_invisible_and_therefore_refused() {
                let assembly = Assembly::new()
                    .with(MACRO_DEFINITION)
                    .with(MACRO_INVOCATION);
                let (_text, index) = parse(&assembly);
                assert!(
                    index
                        .functions()
                        .iter()
                        .all(|found| found.identity.name != "answer"),
                    "the expansion-only function must not appear as a source function"
                );
            }

            #[test]
            fn module_level_items_classify_with_kind_and_exact_span() {
                let assembly = Assembly::new().with(MODULE_ITEMS);
                let (text, index) = parse(&assembly);
                let described: Vec<(&str, &str)> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::ModuleLevel { span, description } => Some((
                            description.as_str(),
                            text.get(span.clone()).expect("the span must slice"),
                        )),
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleIdentity { .. }
                        | Entry::Macro { .. } => None,
                    })
                    .collect();
                assert_eq!(
                    described,
                    vec![
                        ("constant", "pub const LIMIT: u8 = 8;"),
                        ("type alias", "pub type Pair = (u8, u8);"),
                        ("import", "use core::fmt;"),
                    ]
                );
            }

            #[test]
            fn type_definitions_classify_as_module_level_not_functions() {
                let assembly = Assembly::new().with(TYPE_ITEMS);
                let (_text, index) = parse(&assembly);
                assert!(
                    index.functions().is_empty(),
                    "trait method declarations must not become source functions"
                );
                let descriptions: Vec<&str> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::ModuleLevel { description, .. } => Some(description.as_str()),
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleIdentity { .. }
                        | Entry::Macro { .. } => None,
                    })
                    .collect();
                assert_eq!(
                    descriptions,
                    vec!["struct definition", "struct definition", "trait definition"]
                );
            }

            #[test]
            fn inner_attributes_classify_as_module_level_ranges() {
                let assembly = Assembly::new().with(INNER_ATTRIBUTES).with(FREE_FUNCTION);
                let (text, index) = parse(&assembly);
                let spans: Vec<&str> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::ModuleLevel { span, .. } => text.get(span.clone()),
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleIdentity { .. }
                        | Entry::Macro { .. } => None,
                    })
                    .collect();
                assert_eq!(
                    spans,
                    vec!["//! Fixture crate documentation.", "#![allow(dead_code)]"]
                );
            }

            #[test]
            fn a_conventional_test_module_classifies_whole_and_is_not_descended() {
                let assembly = Assembly::new().with(FREE_FUNCTION).with(TEST_MODULE);
                let (text, index) = parse(&assembly);
                let spans: Vec<&str> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::TestModule { span } => text.get(span.clone()),
                        Entry::Function(_)
                        | Entry::ModuleIdentity { .. }
                        | Entry::ModuleLevel { .. }
                        | Entry::Macro { .. } => None,
                    })
                    .collect();
                assert_eq!(spans, vec![TEST_MODULE]);
                assert!(
                    index
                        .functions()
                        .iter()
                        .all(|found| found.identity.name != "double_doubles"),
                    "test functions must not become production targets"
                );
            }

            #[test]
            fn a_non_documentation_comment_stays_outside_every_classified_range() {
                let assembly = Assembly::new().with(LINE_COMMENT).with(FREE_FUNCTION);
                let (text, index) = parse(&assembly);
                let comment_start = text.find(LINE_COMMENT).expect("the comment must render");
                let inside = index.entries().iter().any(|entry| match entry {
                    Entry::Function(found) => found.span.contains(&comment_start),
                    Entry::TestModule { span }
                    | Entry::ModuleIdentity { span, .. }
                    | Entry::ModuleLevel { span, .. }
                    | Entry::Macro { span } => span.contains(&comment_start),
                });
                assert!(
                    !inside,
                    "inert comment bytes must remain unclassified trivia"
                );
            }

            #[test]
            fn the_configuration_matrix_distinguishes_active_inactive_and_unknown() {
                let assembly = Assembly::new()
                    .with(CFG_UNIX_FUNCTION)
                    .with(CFG_WINDOWS_FUNCTION)
                    .with(CFG_FEATURE_FUNCTION)
                    .with(CFG_CUSTOM_FUNCTION)
                    .with(CFG_TREE_FUNCTION)
                    .with(CFG_ANY_UNKNOWN_FUNCTION)
                    .with(CFG_ATTR_FUNCTION)
                    .with(CFG_ATTR_CUSTOM_FUNCTION);
                let (_text, index) = parse(&assembly);
                let expected = [
                    ("when_unix", Activity::Active),
                    ("when_windows", Activity::Inactive),
                    ("when_extra", Activity::Active),
                    ("when_custom", Activity::Unknown),
                    ("when_tree", Activity::Active),
                    ("when_any", Activity::Active),
                    ("when_attr", Activity::Active),
                    ("when_attr_custom", Activity::Unknown),
                ];
                for (name, activity) in expected {
                    assert_eq!(
                        function(&index, name).activity,
                        activity,
                        "activity mismatch for {name}"
                    );
                }
            }

            #[test]
            fn an_active_ancestor_gate_is_inherited_by_nested_functions() {
                let assembly = Assembly::new().with(CFG_MODULE);
                let (_text, index) = parse(&assembly);
                assert_eq!(function(&index, "gated::inside").activity, Activity::Active);
            }

            #[test]
            fn an_inactive_ancestor_gate_deactivates_nested_functions() {
                let assembly = Assembly::new().with(CFG_MODULE);
                let windows = Configuration::new(&["windows"], &[], &[])
                    .expect("the built-in fixture set must validate");
                let index =
                    Index::parse(&assembly.text(), &windows).expect("the fixture must index");
                assert_eq!(
                    function(&index, "gated::inside").activity,
                    Activity::Inactive
                );
            }

            #[test]
            fn an_unknown_ancestor_gate_poisons_nested_functions() {
                let assembly = Assembly::new().with(CFG_CUSTOM_MODULE);
                let (_text, index) = parse(&assembly);
                assert_eq!(
                    function(&index, "vendored::inside_custom").activity,
                    Activity::Unknown
                );
            }

            #[test]
            fn exclusive_configuration_twins_are_both_indexed_with_distinct_activity() {
                let assembly = Assembly::new().with(CFG_TWINS);
                let (_text, index) = parse(&assembly);
                let activities: Vec<Activity> = index
                    .functions()
                    .iter()
                    .filter(|found| found.identity.name == "twin")
                    .map(|found| found.activity)
                    .collect();
                assert_eq!(activities, vec![Activity::Active, Activity::Inactive]);
            }

            #[test]
            fn an_out_of_file_module_declaration_fails_closed() {
                let source = "mod helper;\n";
                let index = Index::parse(source, &unix_configuration())
                    .expect("the declaration must index");
                let classified: Vec<(&str, &str)> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::ModuleLevel { span, description } => Some((
                            description.as_str(),
                            source.get(span.clone()).expect("the span must slice"),
                        )),
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleIdentity { .. }
                        | Entry::Macro { .. } => None,
                    })
                    .collect();
                assert_eq!(
                    classified,
                    vec![("out-of-file module declaration", "mod helper;")]
                );
            }

            #[test]
            fn an_impl_with_a_non_path_self_type_fails_closed() {
                let source =
                    "impl (u8, u8) {\n    fn first(&self) -> u8 {\n        self.0\n    }\n}\n";
                let index =
                    Index::parse(source, &unix_configuration()).expect("the impl must index");
                let classified: Vec<(&str, &str)> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::ModuleLevel { span, description } => Some((
                            description.as_str(),
                            source.get(span.clone()).expect("the span must slice"),
                        )),
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleIdentity { .. }
                        | Entry::Macro { .. } => None,
                    })
                    .collect();
                assert_eq!(
                    classified,
                    vec![(
                        "impl block with an unsupported self type",
                        source.trim_end()
                    )]
                );
            }

            #[test]
            fn a_negative_impl_fails_closed() {
                let source = "impl !Send for Alpha {}\n";
                let index =
                    Index::parse(source, &unix_configuration()).expect("the impl must index");
                let classified: Vec<(&str, &str)> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::ModuleLevel { span, description } => Some((
                            description.as_str(),
                            source.get(span.clone()).expect("the span must slice"),
                        )),
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleIdentity { .. }
                        | Entry::Macro { .. } => None,
                    })
                    .collect();
                assert_eq!(classified, vec![("negative impl block", source.trim_end())]);
            }

            #[test]
            fn associated_macros_and_non_function_items_fail_closed() {
                let source = "impl Alpha {\n    make_answer!();\n\n    const LIMIT: u8 = 1;\n}\n";
                let index =
                    Index::parse(source, &unix_configuration()).expect("the impl must index");
                let classified: Vec<(&str, &str)> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::Macro { span } => Some((
                            "macro",
                            source.get(span.clone()).expect("the span must slice"),
                        )),
                        Entry::ModuleLevel { span, description } => Some((
                            description.as_str(),
                            source.get(span.clone()).expect("the span must slice"),
                        )),
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleIdentity { .. } => None,
                    })
                    .collect();
                assert_eq!(
                    classified,
                    vec![
                        ("macro", "make_answer!();"),
                        ("associated non-function item", "const LIMIT: u8 = 1;"),
                    ]
                );
            }

            #[test]
            fn every_module_level_item_kind_renders_its_stable_description() {
                let source = "pub enum Kind {\n    A,\n}\n\nextern crate core;\n\nextern \"C\" {}\n\n\
                          static FLAG: bool = true;\n\npub trait Alias = Speak;\n\n\
                          pub union Either {\n    left: u8,\n}\n\nfn declared();\n";
                let index =
                    Index::parse(source, &unix_configuration()).expect("the items must index");
                let descriptions: Vec<&str> = index
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::ModuleLevel { description, .. } => Some(description.as_str()),
                        Entry::Function(_)
                        | Entry::TestModule { .. }
                        | Entry::ModuleIdentity { .. }
                        | Entry::Macro { .. } => None,
                    })
                    .collect();
                assert_eq!(
                    descriptions,
                    vec![
                        "enum definition",
                        "extern crate declaration",
                        "foreign module",
                        "static item",
                        "trait alias",
                        "union definition",
                        "unsupported item",
                    ]
                );
            }

            #[test]
            fn refuses_unparseable_source() {
                let error = Index::parse("fn broken(", &unix_configuration())
                    .expect_err("a truncated file must refuse");
                assert!(
                    matches!(error, Error::Parse { .. }),
                    "expected a parse refusal, got {error:?}"
                );
            }

            #[test]
            fn refuses_a_gate_outside_the_supported_predicate_matrix() {
                let error = Index::parse(
                    "#[cfg(version(\"1.70\"))]\nfn probe() {}\n",
                    &unix_configuration(),
                )
                .expect_err("an unsupported predicate must refuse");
                assert!(
                    matches!(
                        error,
                        Error::Gate {
                            source: config::Error::Predicate { .. }
                        }
                    ),
                    "expected a gate refusal, got {error:?}"
                );
            }

            #[test]
            fn refuses_a_module_gate_outside_the_supported_predicate_matrix() {
                let error = Index::parse(
                    "#[cfg(version(\"1.70\"))]\nmod gated {\n    fn probe() {}\n}\n",
                    &unix_configuration(),
                )
                .expect_err("an unsupported module gate must refuse");
                assert!(
                    matches!(
                        error,
                        Error::Gate {
                            source: config::Error::Predicate { .. }
                        }
                    ),
                    "expected a gate refusal, got {error:?}"
                );
            }

            #[test]
            fn refuses_an_impl_gate_outside_the_supported_predicate_matrix() {
                let error = Index::parse(
                    "#[cfg(version(\"1.70\"))]\nimpl Alpha {\n    fn probe(&self) {}\n}\n",
                    &unix_configuration(),
                )
                .expect_err("an unsupported impl gate must refuse");
                assert!(
                    matches!(
                        error,
                        Error::Gate {
                            source: config::Error::Predicate { .. }
                        }
                    ),
                    "expected a gate refusal, got {error:?}"
                );
            }

            #[test]
            fn refuses_a_method_gate_outside_the_supported_predicate_matrix() {
                let error = Index::parse(
                    "impl Alpha {\n    #[cfg(version(\"1.70\"))]\n    fn probe(&self) {}\n}\n",
                    &unix_configuration(),
                )
                .expect_err("an unsupported method gate must refuse");
                assert!(
                    matches!(
                        error,
                        Error::Gate {
                            source: config::Error::Predicate { .. }
                        }
                    ),
                    "expected a gate refusal, got {error:?}"
                );
            }
        }
    }

    mod display {
        use super::super::Error;
        use crate::source::config;

        #[test]
        fn renders_a_parse_refusal() {
            let error = Error::Parse {
                message: "unexpected token".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "source file did not parse: unexpected token"
            );
        }

        #[test]
        fn renders_a_gate_refusal() {
            let error = Error::Gate {
                source: config::Error::Universe {
                    name: "tokio_unstable".to_owned(),
                },
            };
            assert_eq!(
                error.to_string(),
                "configuration gate refused: configuration name \"tokio_unstable\" is outside the \
                 built-in universe"
            );
        }
    }

    mod source {
        use super::super::Error;
        use crate::source::config;
        use core::error::Error as _;

        #[test]
        fn a_parse_refusal_has_no_source() {
            let error = Error::Parse {
                message: "unexpected token".to_owned(),
            };
            assert!(error.source().is_none(), "a parse refusal wraps no source");
        }

        #[test]
        fn a_gate_refusal_exposes_the_evaluation_failure() {
            let error = Error::Gate {
                source: config::Error::Universe {
                    name: "tokio_unstable".to_owned(),
                },
            };
            let inner = error
                .source()
                .expect("a gate refusal must expose its source");
            assert_eq!(
                inner.to_string(),
                "configuration name \"tokio_unstable\" is outside the built-in universe"
            );
        }
    }

    mod functions {
        use super::{Assembly, parse};
        use fixture_harness::source::{ALPHA_IMPL, FREE_FUNCTION, TYPE_ITEMS};

        #[test]
        fn returns_functions_in_discovery_order() {
            let assembly = Assembly::new()
                .with(FREE_FUNCTION)
                .with(TYPE_ITEMS)
                .with(ALPHA_IMPL);
            let (_text, index) = parse(&assembly);
            let names: Vec<String> = index
                .functions()
                .iter()
                .map(|found| found.identity.name.clone())
                .collect();
            assert_eq!(
                names,
                vec!["double".to_owned(), "name".to_owned(), "helper".to_owned()]
            );
        }
    }

    mod identity {
        mod qualified {
            use super::super::super::{Identity, Owner};

            #[test]
            fn renders_owner_qualified_projections_distinctly() {
                let expected = [
                    (Owner::Free, "app::run"),
                    (
                        Owner::Inherent {
                            type_name: "Alpha".to_owned(),
                        },
                        "app::Alpha::run",
                    ),
                    (
                        Owner::Trait {
                            trait_name: "Speak".to_owned(),
                            type_name: "Alpha".to_owned(),
                        },
                        "app::<Speak for Alpha>::run",
                    ),
                ];
                for (owner, rendered) in expected {
                    let identity = Identity {
                        module_path: vec!["app".to_owned()],
                        owner,
                        name: "run".to_owned(),
                    };
                    assert_eq!(identity.qualified(), rendered);
                }
            }
        }

        mod has_extended_identifier {
            use super::super::super::{Identity, Owner};

            #[test]
            fn trait_owners_classify_each_extended_identifier_position() {
                let cases = [
                    (Vec::new(), Owner::Free, "run", false),
                    (vec!["r#module".to_owned()], Owner::Free, "run", true),
                    (
                        Vec::new(),
                        Owner::Inherent {
                            type_name: "Type".to_owned(),
                        },
                        "run",
                        false,
                    ),
                    (
                        Vec::new(),
                        Owner::Inherent {
                            type_name: "Caf\u{e9}".to_owned(),
                        },
                        "run",
                        true,
                    ),
                    (
                        Vec::new(),
                        Owner::Trait {
                            trait_name: "Trait".to_owned(),
                            type_name: "Type".to_owned(),
                        },
                        "run",
                        false,
                    ),
                    (
                        Vec::new(),
                        Owner::Trait {
                            trait_name: "r#type".to_owned(),
                            type_name: "Type".to_owned(),
                        },
                        "run",
                        true,
                    ),
                    (
                        Vec::new(),
                        Owner::Trait {
                            trait_name: "Trait".to_owned(),
                            type_name: "Caf\u{e9}".to_owned(),
                        },
                        "run",
                        true,
                    ),
                    (
                        Vec::new(),
                        Owner::Trait {
                            trait_name: "From<r#type>".to_owned(),
                            type_name: "Type".to_owned(),
                        },
                        "run",
                        true,
                    ),
                    (
                        Vec::new(),
                        Owner::Trait {
                            trait_name: "From<Caf\u{e9}>".to_owned(),
                            type_name: "Type".to_owned(),
                        },
                        "run",
                        true,
                    ),
                    (Vec::new(), Owner::Free, "r#run", true),
                ];

                let classified: Vec<(bool, bool)> = cases
                    .into_iter()
                    .map(|(module_path, owner, name, expected)| {
                        let identity = Identity {
                            module_path,
                            owner,
                            name: name.to_owned(),
                        };
                        (identity.has_extended_identifier(), expected)
                    })
                    .collect();

                assert!(
                    classified
                        .iter()
                        .all(|(actual, expected)| actual == expected)
                );
            }
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "generated fixtures fail by panicking; the harness reports the message"
)]
mod proptests {
    mod index {
        mod parse {
            use crate::source::config::Configuration;
            use crate::source::index::{
                Index, has_extended_identifier, trait_path_text, type_path_text,
            };
            use proptest::prelude::*;
            use syn::{Path, Type, TypeParamBound};

            fn unix_configuration() -> Configuration {
                Configuration::new(
                    &["unix", "debug_assertions"],
                    &[("target_os", "linux"), ("target_family", "unix")],
                    &["default", "extra"],
                )
                .expect("the built-in fixture set must validate")
            }

            proptest! {
                #[test]
                fn exercises_every_impl_owner_and_path_boundary(
                    suffix in "[A-Z][A-Za-z0-9]{0,7}",
                ) {
                    let path_cases = [
                        ("From", Some("From")),
                        ("From<process::Error>", Some("From<process::Error>")),
                        ("Convert<source::Error,target::Error>", Some("Convert<source::Error,target::Error>")),
                        ("From<Vec<u8>>", None),
                        ("From<<Type as Trait>::Assoc>", None),
                        ("Borrow<'a>", None),
                    ];
                    for (text, expected) in path_cases {
                        let path = syn::parse_str::<Path>(text)
                            .expect("the fixed trait path must parse");
                        let rendered = trait_path_text(&path);
                        prop_assert_eq!(rendered.as_deref(), expected);
                    }
                    let parsed_parenthesized = syn::parse_str::<TypeParamBound>("Fn()")
                        .expect("the fixed parenthesized trait bound must parse");
                    let TypeParamBound::Trait(parenthesized_bound) = parsed_parenthesized else {
                        return Err(TestCaseError::fail(
                            "the fixed parenthesized bound must be a trait",
                        ));
                    };
                    prop_assert_eq!(trait_path_text(&parenthesized_bound.path), None);

                    let supported = syn::parse_str::<Type>(&format!("model::Type{suffix}"))
                        .expect("the generated type path must parse");
                    prop_assert_eq!(
                        type_path_text(&supported),
                        Some(format!("model::Type{suffix}")),
                    );
                    let unsupported = syn::parse_str::<Type>("(u8, u8)")
                        .expect("the fixed tuple type must parse");
                    prop_assert_eq!(type_path_text(&unsupported), None);
                    let ordinary = format!("module::Type{suffix}");
                    let ordinary_extended = has_extended_identifier(&ordinary);
                    let raw_extended = has_extended_identifier("module::r#type");
                    let unicode_extended = has_extended_identifier("module::Caf\u{e9}");
                    prop_assert!(!ordinary_extended);
                    prop_assert!(raw_extended);
                    prop_assert!(unicode_extended);

                    let type_name = format!("Type{suffix}");
                    let sources = [
                        "impl (u8, u8) { fn first(&self) {} }".to_owned(),
                        format!("impl !Send for {type_name} {{}}"),
                        format!("impl From<Vec<u8>> for {type_name} {{ fn from(_: Vec<u8>) -> Self {{ Self }} }}"),
                        format!(
                            "#[cfg(unix)] impl {type_name} {{\n\
                                 pub fn build() -> Self {{ Self }}\n\
                                 fn helper(&self) {{}}\n\
                                 make_value!();\n\
                                 const LIMIT: u8 = 1;\n\
                             }}"
                        ),
                        format!(
                            "impl From<process::Error> for {type_name} {{\n\
                                 fn from(_: process::Error) -> Self {{ Self }}\n\
                             }}"
                        ),
                    ];
                    for source in sources {
                        let index = Index::parse(&source, &unix_configuration())
                            .map_err(|error| {
                                TestCaseError::fail(format!(
                                    "the fixed impl boundary must index: {source:?}: {error}"
                                ))
                            })?;
                        prop_assert!(!index.entries().is_empty());
                    }
                    for source in [
                        format!("#[cfg(42)] impl {type_name} {{}}"),
                        format!("impl {type_name} {{ #[cfg(42)] fn refused() {{}} }}"),
                    ] {
                        prop_assert!(Index::parse(&source, &unix_configuration()).is_err());
                    }
                }

                #[test]
                fn generated_raw_function_names_retain_their_exact_parser_spelling(
                    suffix in "[a-z0-9_]{0,15}",
                ) {
                    let name = format!("r#generated_{suffix}");
                    let source = format!("fn {name}() {{}}\n");

                    let index = Index::parse(&source, &unix_configuration())
                        .expect("the generated raw function must index");

                    let functions = index.functions();
                    prop_assert_eq!(functions.len(), 1);
                    let Some(function) = functions.first() else {
                        return Err(TestCaseError::fail(
                            "the generated raw function must be indexed",
                        ));
                    };
                    prop_assert_eq!(function.identity.name.as_str(), name.as_str());
                    prop_assert_eq!(
                        source.get(function.span.clone()),
                        Some(source.trim_end()),
                    );
                }
            }
        }
    }

    mod identity {
        mod has_extended_identifier {
            use crate::source::index::{Identity, Owner};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn classifies_every_owner_position_for_generated_names(
                    suffix in "[a-z0-9_]{0,15}",
                ) {
                    let name = format!("run{suffix}");
                    let cases = [
                        (Vec::new(), Owner::Free, name.clone(), false),
                        (vec!["r#module".to_owned()], Owner::Free, name.clone(), true),
                        (
                            Vec::new(),
                            Owner::Inherent {
                                type_name: format!("Type{suffix}"),
                            },
                            name.clone(),
                            false,
                        ),
                        (
                            Vec::new(),
                            Owner::Inherent {
                                type_name: "Caf\u{e9}".to_owned(),
                            },
                            name.clone(),
                            true,
                        ),
                        (
                            Vec::new(),
                            Owner::Trait {
                                trait_name: format!("From<process::Error{suffix}>"),
                                type_name: format!("Type{suffix}"),
                            },
                            name.clone(),
                            false,
                        ),
                        (
                            Vec::new(),
                            Owner::Trait {
                                trait_name: "From<r#type>".to_owned(),
                                type_name: format!("Type{suffix}"),
                            },
                            name.clone(),
                            true,
                        ),
                        (
                            Vec::new(),
                            Owner::Trait {
                                trait_name: format!("From<Error{suffix}>"),
                                type_name: "Caf\u{e9}".to_owned(),
                            },
                            name,
                            true,
                        ),
                        (Vec::new(), Owner::Free, "r#run".to_owned(), true),
                    ];

                    for (module_path, owner, case_name, expected) in cases {
                        let identity = Identity {
                            module_path,
                            owner,
                            name: case_name,
                        };
                        prop_assert_eq!(identity.has_extended_identifier(), expected);
                    }
                }

                #[test]
                fn accepts_every_generated_ascii_trait_argument(suffix in "[a-z0-9_]{0,15}") {
                    let identity = Identity {
                        module_path: Vec::new(),
                        owner: Owner::Trait {
                            trait_name: format!("From<Generated{suffix}>"),
                            type_name: "Type".to_owned(),
                        },
                        name: "run".to_owned(),
                    };

                    let extended = identity.has_extended_identifier();

                    prop_assert_eq!(extended, false);
                }

                #[test]
                fn detects_every_generated_raw_trait_argument(suffix in "[a-z0-9_]{0,15}") {
                    let identity = Identity {
                        module_path: Vec::new(),
                        owner: Owner::Trait {
                            trait_name: format!("From<r#generated_{suffix}>"),
                            type_name: "Type".to_owned(),
                        },
                        name: "run".to_owned(),
                    };

                    let extended = identity.has_extended_identifier();

                    prop_assert_eq!(extended, true);
                }
            }
        }
    }
}
