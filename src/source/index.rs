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

use crate::model::function::MAX_TRAIT_ARGUMENTS;
use crate::source::config::{self, Activity, Configuration, attribute_activity};
use core::error;
use core::fmt;
use core::ops::Range;
use proc_macro2::Span;
use syn::punctuated::Punctuated;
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

/// Refuses ordinary-main admission when an effective attribute can suppress it.
fn permits_standard_entrypoint(meta: &Meta, configuration: &Configuration) -> Result<bool, Error> {
    if meta.path().is_ident("no_main") {
        return Ok(false);
    }
    if !meta.path().is_ident("cfg_attr") {
        return Ok(true);
    }
    let Meta::List(list) = meta else {
        return Err(config::Error::Predicate {
            detail: "cfg_attr requires a predicate and at least one attribute".to_owned(),
        }
        .into());
    };
    let parts = list
        .parse_args_with(Punctuated::<Meta, syn::Token![,]>::parse_terminated)
        .map_err(|source| config::Error::Syntax {
            message: source.to_string(),
        })?;
    let mut attributes = parts.iter();
    let predicate = attributes.next().ok_or_else(|| config::Error::Predicate {
        detail: "cfg_attr requires a predicate and at least one attribute".to_owned(),
    })?;
    if config::evaluate(predicate, configuration)? == Activity::Inactive {
        return Ok(true);
    }
    attributes.try_fold(true, |admitted, attribute| {
        permits_standard_entrypoint(attribute, configuration).map(|permitted| admitted && permitted)
    })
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
    /// The enclosing impl header, including outer and inner attributes.
    /// This selects affected methods without widening their executable spans.
    pub impl_header: Option<Range<usize>>,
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

/// One classified source range of ARCHITECTURE Section 7.3.
///
/// Method entries also carry their enclosing impl header as a selection
/// range. Bytes outside entries and header ranges are not function-owned
/// and are currently classified as ignorable.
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
    /// Whether effective inner attributes permit a standard Rust entrypoint.
    standard_entrypoint: bool,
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
        let standard_entrypoint = file.attrs.iter().try_fold(true, |admitted, attribute| {
            permits_standard_entrypoint(&attribute.meta, configuration)
                .map(|permitted| admitted && permitted)
        })?;
        walk_items(
            &file.items,
            &[],
            &[],
            &attributes_gate(&file.attrs, configuration)?,
            configuration,
            &mut entries,
        )?;
        Ok(Self {
            entries,
            standard_entrypoint,
        })
    }

    /// Whether inner attributes permit a standard Rust entrypoint.
    #[inline]
    #[must_use]
    pub const fn standard_entrypoint(&self) -> bool {
        self.standard_entrypoint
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
    inherited_const_names: &[String],
    ancestors: &Gate,
    configuration: &Configuration,
    entries: &mut Vec<Entry>,
) -> Result<(), Error> {
    let mut const_names = inherited_const_names.to_vec();
    const_names.extend(items.iter().filter_map(|item| match item {
        Item::Const(constant) => Some(constant.ident.to_string()),
        _ => None,
    }));
    for item in items {
        walk_item(
            item,
            module_path,
            &const_names,
            ancestors,
            configuration,
            entries,
        )?;
    }
    Ok(())
}

/// Classifies one item, recursing into inline modules and impls.
fn walk_item(
    item: &Item,
    module_path: &[String],
    const_names: &[String],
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
                impl_header: None,
                line: span.start().line,
                activity: gate.activity,
                evidence: gate.evidence().cloned(),
                exposure: exposure_of(&function.vis),
                explicit_inputs: ExplicitInputs::from_empty(function.sig.inputs.is_empty()),
            }));
            Ok(())
        }
        Item::Mod(module) => walk_module(
            module,
            module_path,
            const_names,
            ancestors,
            configuration,
            entries,
        ),
        Item::Impl(block) => walk_impl(
            block,
            module_path,
            const_names,
            ancestors,
            configuration,
            entries,
        ),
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
    const_names: &[String],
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
        walk_items(items, &extended, const_names, &gate, configuration, entries)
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
    const_names: &[String],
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
            let trait_name = match trait_path_projection(path, &block.generics, const_names) {
                TraitPathProjection::Supported(trait_name) => trait_name,
                TraitPathProjection::Unsupported => {
                    entries.push(Entry::ModuleLevel {
                        span: block.span().byte_range(),
                        description: "impl block with an unsupported trait path".to_owned(),
                    });
                    return Ok(());
                }
                TraitPathProjection::TooManyArguments { length } => {
                    entries.push(Entry::ModuleLevel {
                        span: block.span().byte_range(),
                        description: format!(
                            "impl block with trait generic argument count is {length}, above the limit of {MAX_TRAIT_ARGUMENTS}"
                        ),
                    });
                    return Ok(());
                }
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
    let header_end = block
        .attrs
        .iter()
        .map(|attribute| attribute.span().byte_range().end)
        .fold(block.brace_token.span.open().byte_range().end, usize::max);
    let impl_header = block.span().byte_range().start..header_end;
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
                    impl_header: Some(impl_header.clone()),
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

/// One bounded parser-origin trait projection.
enum TraitPathProjection {
    /// The complete supported canonical text.
    Supported(String),
    /// A syntactic category outside the exact identity grammar.
    Unsupported,
    /// The first recursive argument node above the shared ceiling.
    TooManyArguments {
        /// The refused aggregate recursive node count.
        length: usize,
    },
}

/// One fully validated nominal source path ready for infallible rendering.
struct NominalProjection<'syntax> {
    /// The parser-origin path whose final generic arguments were validated.
    path: &'syntax syn::Path,
    /// The validated recursive arguments in source order.
    arguments: Vec<ArgumentProjection<'syntax>>,
}

/// A validated generic argument, retaining its syntactic category.
enum ArgumentProjection<'syntax> {
    /// A type accepted by the bounded source grammar.
    Type(TypeProjection<'syntax>),
    /// An explicit parser-validated lifetime.
    Lifetime(&'syntax syn::Lifetime),
}

/// A validated type, retaining reference structure before rendering.
enum TypeProjection<'syntax> {
    /// A nominal path with validated generic arguments.
    Nominal(NominalProjection<'syntax>),
    /// A reference with a validated referent.
    Reference {
        /// The parser-origin lifetime and mutability.
        reference: &'syntax syn::TypeReference,
        /// The validated referent.
        referent: Box<Self>,
    },
}

/// Validates the recursive argument domain before allocating its rendering.
fn trait_path_projection(
    path: &syn::Path,
    generics: &syn::Generics,
    const_names: &[String],
) -> TraitPathProjection {
    let mut argument_count: usize = 0;
    let projection = match validate_nominal_path(path, generics, const_names, &mut argument_count) {
        Ok(projection) => projection,
        Err(refusal) => return refusal,
    };

    let mut rendered = String::new();
    render_nominal_projection(&projection, &mut rendered);
    TraitPathProjection::Supported(rendered)
}

/// Validates one nominal path while consuming its shared recursive-node budget.
fn validate_nominal_path<'syntax>(
    path: &'syntax syn::Path,
    generics: &syn::Generics,
    const_names: &[String],
    argument_count: &mut usize,
) -> Result<NominalProjection<'syntax>, TraitPathProjection> {
    let final_index = path.segments.len().wrapping_sub(1);
    let mut projected_arguments = Vec::new();
    for (index, segment) in path.segments.iter().enumerate() {
        let unsupported_position =
            index != final_index && !matches!(segment.arguments, PathArguments::None);
        if unsupported_position {
            return Err(TraitPathProjection::Unsupported);
        }
        if index != final_index {
            continue;
        }
        // `syn::parse_file` rejects parenthesized impl-trait owners before
        // indexing; the public parser-boundary witness pins that invariant.
        match &segment.arguments {
            PathArguments::None => {}
            PathArguments::Parenthesized(_) => {
                return Err(TraitPathProjection::Unsupported);
            }
            PathArguments::AngleBracketed(arguments) => {
                if arguments.args.is_empty() {
                    return Err(TraitPathProjection::Unsupported);
                }
                for generic_argument in &arguments.args {
                    let projection = match generic_argument {
                        GenericArgument::Type(type_argument) => ArgumentProjection::Type(
                            validate_type(type_argument, generics, const_names, argument_count)?,
                        ),
                        GenericArgument::Lifetime(lifetime) => {
                            consume_argument_node(argument_count)?;
                            ArgumentProjection::Lifetime(lifetime)
                        }
                        _ => return Err(TraitPathProjection::Unsupported),
                    };
                    projected_arguments.push(projection);
                }
            }
        }
    }
    Ok(NominalProjection {
        path,
        arguments: projected_arguments,
    })
}

/// Consumes one retained syntax node before allocating its carrier.
const fn consume_argument_node(argument_count: &mut usize) -> Result<(), TraitPathProjection> {
    let length = argument_count.wrapping_add(1);
    if length > MAX_TRAIT_ARGUMENTS {
        return Err(TraitPathProjection::TooManyArguments { length });
    }
    *argument_count = length;
    Ok(())
}

/// Validates reference structure and nominal referents under one shared budget.
fn validate_type<'syntax>(
    argument: &'syntax Type,
    generics: &syn::Generics,
    const_names: &[String],
    argument_count: &mut usize,
) -> Result<TypeProjection<'syntax>, TraitPathProjection> {
    consume_argument_node(argument_count)?;
    match argument {
        Type::Path(type_argument) => {
            if type_argument.qself.is_some()
                || has_ambiguous_const_spelling(&type_argument.path, generics, const_names)
            {
                return Err(TraitPathProjection::Unsupported);
            }
            Ok(TypeProjection::Nominal(validate_nominal_path(
                &type_argument.path,
                generics,
                const_names,
                argument_count,
            )?))
        }
        Type::Reference(reference) => {
            if reference.lifetime.is_some() {
                consume_argument_node(argument_count)?;
            }
            let referent = validate_type(&reference.elem, generics, const_names, argument_count)?;
            Ok(TypeProjection::Reference {
                reference,
                referent: Box::new(referent),
            })
        }
        _ => Err(TraitPathProjection::Unsupported),
    }
}

/// Whether parser-only identity recognizes an ambiguous const spelling.
fn has_ambiguous_const_spelling(
    path: &syn::Path,
    generics: &syn::Generics,
    const_names: &[String],
) -> bool {
    if path.leading_colon.is_some() || path.segments.len() != 1 {
        return false;
    }
    path.segments.iter().any(|segment| {
        matches!(segment.arguments, PathArguments::None)
            && (generics
                .const_params()
                .any(|parameter| parameter.ident == segment.ident)
                || const_names
                    .iter()
                    .any(|name| segment.ident == name.as_str()))
    })
}

/// Renders one validated nominal source path without further refusal states.
fn render_nominal_projection(projection: &NominalProjection<'_>, rendered: &mut String) {
    for (index, segment) in projection.path.segments.iter().enumerate() {
        if index > 0 {
            rendered.push_str("::");
        }
        rendered.push_str(&segment.ident.to_string());
    }
    if let Some((first, remaining)) = projection.arguments.split_first() {
        rendered.push('<');
        render_argument_projection(first, rendered);
        for argument in remaining {
            rendered.push(',');
            render_argument_projection(argument, rendered);
        }
        rendered.push('>');
    }
}

/// Renders a validated generic argument without rechecking its syntax.
fn render_argument_projection(projection: &ArgumentProjection<'_>, rendered: &mut String) {
    match projection {
        ArgumentProjection::Type(argument) => render_type_projection(argument, rendered),
        ArgumentProjection::Lifetime(lifetime) => rendered.push_str(&lifetime.to_string()),
    }
}

/// Renders a validated type, preserving reference lifetime and mutability.
fn render_type_projection(projection: &TypeProjection<'_>, rendered: &mut String) {
    match projection {
        TypeProjection::Nominal(path) => render_nominal_projection(path, rendered),
        TypeProjection::Reference {
            reference,
            referent,
        } => {
            rendered.push('&');
            if let Some(lifetime) = &reference.lifetime {
                rendered.push_str(&lifetime.to_string());
                rendered.push(' ');
            }
            if reference.mutability.is_some() {
                rendered.push_str("mut ");
            }
            render_type_projection(referent, rendered);
        }
    }
}

/// Whether a `::`-separated parser-origin path contains a raw or
/// non-ASCII Rust identifier.
fn has_extended_identifier(text: &str) -> bool {
    text.split("::")
        .any(|component| component.starts_with("r#") || !component.is_ascii())
}

/// Whether one canonical trait path contains a raw or non-ASCII identifier.
fn has_extended_trait_identifier(text: &str) -> bool {
    text.split([':', '<', '>', ',', '&', '\'', ' '])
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

    mod permits_standard_entrypoint {
        use super::unix_configuration;
        use crate::source::index::Index;

        #[test]
        fn refuses_malformed_entrypoint_conditions() {
            for attribute in [
                "cfg_attr",
                "cfg_attr()",
                "cfg_attr(=)",
                "cfg_attr(not(), no_main)",
            ] {
                let source = format!("#![{attribute}]\nfn main() {{}}\n");
                assert!(
                    Index::parse(&source, &unix_configuration()).is_err(),
                    "{attribute}"
                );
            }
        }
    }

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

    /// Verifies one syntactically valid but unsupported trait owner shape.
    fn assert_trait_path_non_targeting(text: &str) {
        let source = format!("struct Target; impl {text} for Target {{ fn convert() {{}} }}");
        assert_trait_source_non_targeting(&source);
    }

    /// Verifies one complete impl with an unsupported trait owner shape.
    fn assert_trait_source_non_targeting(source: &str) {
        let index = Index::parse(source, &unix_configuration())
            .expect("the unsupported trait path must remain valid Rust syntax");
        let descriptions = index
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                super::Entry::ModuleLevel { description, .. }
                    if description == "impl block with an unsupported trait path" =>
                {
                    Some(description.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        assert!(index.functions().is_empty());
        assert_eq!(descriptions, ["impl block with an unsupported trait path"]);
    }

    mod index {
        mod standard_entrypoint {
            use crate::source::config::Configuration;
            use crate::source::index::Index;

            #[test]
            fn distinguishes_effective_entrypoint_suppression() {
                let configuration = Configuration::new(&[], &[], &[]).expect("valid configuration");
                for (attribute, expected) in [
                    ("", true),
                    ("#![no_main]", false),
                    ("#![cfg_attr(all(), no_main)]", false),
                    ("#![cfg_attr(any(), no_main)]", true),
                    ("#![cfg_attr(custom, no_main)]", false),
                    ("#![cfg_attr(all(), allow(dead_code))]", true),
                ] {
                    let index =
                        Index::parse(&format!("{attribute}\nfn main() {{}}"), &configuration)
                            .expect("valid source must index");
                    assert_eq!(index.standard_entrypoint(), expected, "{attribute}");
                }
            }
        }

        mod parse {
            use super::super::super::{
                Activity, Entry, Error, ExplicitInputs, MAX_TRAIT_ARGUMENTS, Owner,
                TraitPathProjection, has_ambiguous_const_spelling, trait_path_projection,
            };
            use super::super::{Assembly, Index, function, owned_text, parse, unix_configuration};
            use crate::source::config::{self, Configuration};
            use fixture_harness::source::{
                ALPHA_IMPL, BETA_IMPL, CFG_ANY_UNKNOWN_FUNCTION, CFG_ATTR_CUSTOM_FUNCTION,
                CFG_ATTR_FUNCTION, CFG_CUSTOM_FUNCTION, CFG_CUSTOM_MODULE, CFG_FEATURE_FUNCTION,
                CFG_MODULE, CFG_TREE_FUNCTION, CFG_TWINS, CFG_UNIX_FUNCTION, CFG_WINDOWS_FUNCTION,
                FREE_FUNCTION, GENERIC_FUNCTION, INNER_ATTRIBUTES, LINE_COMMENT, MACRO_DEFINITION,
                MACRO_INVOCATION, MODULE_ITEMS, NESTED_MODULE, SPEAK_IMPL, TEST_MODULE, TYPE_ITEMS,
            };
            use syn::punctuated::Punctuated;
            use syn::token::Paren;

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
                          }\n\
                          impl Convert<process::Error, selection::Error> for Failure {\n\
                              fn convert() -> Self { Self }\n\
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
                        "<Convert<process::Error,selection::Error> for Failure>::convert",
                    ]
                );
            }

            #[test]
            fn nested_trait_arguments_retain_canonical_owner_identity() {
                let source = "impl<T> TryFrom<Dag<NestedWorkflow<T>>> for Workflow<T> {\n\
                                  type Error = Error;\n\
                                  fn try_from(_: Dag<NestedWorkflow<T>>) -> Result<Self, Self::Error> { todo!() }\n\
                              }\n\
                              impl<T> TryFrom<RawWorkflow<T>> for Workflow<T> {\n\
                                  type Error = Error;\n\
                                  fn try_from(_: RawWorkflow<T>) -> Result<Self, Self::Error> { todo!() }\n\
                              }\n";

                let index = Index::parse(source, &unix_configuration())
                    .expect("supported nested identities must index");
                let identities = index
                    .functions()
                    .into_iter()
                    .map(|function| function.identity.qualified())
                    .collect::<Vec<_>>();

                assert_eq!(
                    identities,
                    [
                        "<TryFrom<Dag<NestedWorkflow<T>>> for Workflow>::try_from",
                        "<TryFrom<RawWorkflow<T>> for Workflow>::try_from",
                    ]
                );
            }

            #[test]
            fn qualified_self_trait_arguments_are_non_targeting() {
                super::super::assert_trait_path_non_targeting("From<<Type as Trait>::Associated>");
            }

            #[test]
            fn lifetime_trait_arguments_retain_source_identity() {
                for trait_name in [
                    "Borrow<'a>",
                    "Borrow<'static>",
                    "Borrow<'_>",
                    "Borrow<'a,Input>",
                ] {
                    let source = format!(
                        "struct Target; impl {trait_name} for Target {{ fn convert() {{}} }}"
                    );
                    let index = Index::parse(&source, &unix_configuration())
                        .expect("lifetime arguments must index");
                    assert_eq!(
                        index
                            .functions()
                            .first()
                            .expect("one method must index")
                            .identity
                            .qualified(),
                        format!("<{trait_name} for Target>::convert")
                    );
                }
            }

            #[test]
            fn const_trait_arguments_are_non_targeting() {
                super::super::assert_trait_path_non_targeting("Array<3>");
            }

            #[test]
            fn nested_const_parameter_trait_arguments_are_non_targeting() {
                super::super::assert_trait_source_non_targeting(
                    "struct Target;\n\
                     impl<const N: usize> Convert<Outer<N>> for Target {\n\
                         fn convert() {}\n\
                     }\n",
                );
            }

            #[test]
            fn bare_module_const_trait_arguments_are_non_targeting() {
                super::super::assert_trait_source_non_targeting(
                    "const C: usize = 1;\n\
                     struct Target;\n\
                     impl Convert<Outer<C>> for Target {\n\
                         fn convert() {}\n\
                     }\n",
                );
            }

            #[test]
            fn enclosing_inline_module_consts_are_non_targeting() {
                super::super::assert_trait_source_non_targeting(
                    "mod outer {\n\
                         const C: usize = 1;\n\
                         trait Convert<T> { fn convert(); }\n\
                         struct Wrapper<const VALUE: usize>;\n\
                         mod inner {\n\
                             use super::{C, Convert, Wrapper};\n\
                             struct Target;\n\
                             impl Convert<Wrapper<C>> for Target {\n\
                                 fn convert() {}\n\
                             }\n\
                         }\n\
                     }\n",
                );
            }

            #[test]
            fn same_spelled_type_and_const_parameter_are_non_targeting_without_resolution() {
                super::super::assert_trait_source_non_targeting(
                    "type N = u8;\n\
                     struct Target<const VALUE: usize>;\n\
                     impl<const N: usize> Convert<N> for Target<{ N }> {\n\
                         fn convert() {}\n\
                     }\n",
                );
            }

            #[test]
            fn const_parameter_discrimination_preserves_distinct_type_paths() {
                let block = syn::parse_str::<syn::ItemImpl>(
                    "impl<T, const N: usize> Convert<T> for Target {}",
                )
                .expect("the generic impl must parse");
                let path = |text| {
                    syn::parse_str::<syn::TypePath>(text)
                        .expect("the type path must parse")
                        .path
                };

                assert!(has_ambiguous_const_spelling(
                    &path("N"),
                    &block.generics,
                    &[],
                ));
                for distinct_type in ["T", "Other", "::N", "module::N", "N<T>"] {
                    assert!(!has_ambiguous_const_spelling(
                        &path(distinct_type),
                        &block.generics,
                        &[],
                    ));
                }
                assert!(has_ambiguous_const_spelling(
                    &path("C"),
                    &block.generics,
                    &["C".to_owned()],
                ));
            }

            #[test]
            fn associated_trait_constraints_are_non_targeting() {
                super::super::assert_trait_path_non_targeting("Iterator<Item = u8>");
            }

            #[test]
            fn empty_trait_argument_lists_are_non_targeting() {
                super::super::assert_trait_path_non_targeting("From<>");
            }

            #[test]
            fn impl_headers_are_separate_from_method_spans() {
                let source = "#[allow(dead_code)]\nimpl<'a> Convert<&'a Input> for Target {\n    #![allow(unused)]\n    fn first() {}\n    fn second() {}\n}\nfn free() {}\n";
                let index = Index::parse(source, &unix_configuration())
                    .expect("the method ownership witness must parse");
                for found in index.functions() {
                    let expected_header = if found.identity.name == "free" {
                        None
                    } else {
                        Some(
                            "#[allow(dead_code)]\nimpl<'a> Convert<&'a Input> for Target {\n    #![allow(unused)]",
                        )
                    };
                    assert_eq!(
                        found.impl_header.clone().and_then(|span| source.get(span)),
                        expected_header
                    );
                    assert_eq!(
                        source.get(found.span.clone()),
                        Some(format!("fn {}() {{}}", found.identity.name).as_str())
                    );
                }
            }

            #[test]
            fn reference_trait_arguments_retain_source_identity() {
                for trait_name in [
                    "From<&str>",
                    "From<&mut Input>",
                    "From<&'a Input>",
                    "From<&'static mut Input>",
                    "From<&'_ Input>",
                    "From<&&Input>",
                    "From<&mut &Input>",
                    "From<Wrapper<&'a Input>>",
                ] {
                    let source = format!(
                        "struct Target; impl {trait_name} for Target {{ fn convert() {{}} }}"
                    );
                    let index = Index::parse(&source, &unix_configuration())
                        .expect("reference arguments must index");
                    assert_eq!(
                        index
                            .functions()
                            .first()
                            .expect("one method must index")
                            .identity
                            .qualified(),
                        format!("<{trait_name} for Target>::convert")
                    );
                }
            }

            #[test]
            fn unsupported_reference_referents_remain_non_targeting() {
                for trait_name in [
                    "From<&(u8,u8)>",
                    "From<&[u8]>",
                    "From<&[u8;3]>",
                    "From<Wrapper<&(u8,u8)>>",
                ] {
                    super::super::assert_trait_path_non_targeting(trait_name);
                }
                super::super::assert_trait_source_non_targeting(
                    "struct Target; impl<const N: usize> Convert<&N> for Target { fn convert() {} }",
                );
            }

            #[test]
            fn references_and_explicit_lifetimes_share_the_node_budget() {
                for (argument, supported) in [
                    (
                        format!("{}Input", "&".repeat(MAX_TRAIT_ARGUMENTS - 1)),
                        true,
                    ),
                    (format!("{}Input", "&".repeat(MAX_TRAIT_ARGUMENTS)), false),
                    (
                        format!("&'a {}Input", "&".repeat(MAX_TRAIT_ARGUMENTS - 3)),
                        true,
                    ),
                    (
                        format!("&'a {}Input", "&".repeat(MAX_TRAIT_ARGUMENTS - 2)),
                        false,
                    ),
                    (
                        format!("{}Input", "'a,".repeat(MAX_TRAIT_ARGUMENTS - 1)),
                        true,
                    ),
                    (format!("{}Input", "'a,".repeat(MAX_TRAIT_ARGUMENTS)), false),
                    (format!("{}'a", "'a,".repeat(MAX_TRAIT_ARGUMENTS)), false),
                    (
                        format!("{}&'a Input", "&".repeat(MAX_TRAIT_ARGUMENTS - 1)),
                        false,
                    ),
                ] {
                    let source = format!(
                        "struct Target; impl Convert<{argument}> for Target {{ fn convert() {{}} }}"
                    );
                    let index = Index::parse(&source, &unix_configuration())
                        .expect("budget witnesses must parse");
                    assert_eq!(!index.functions().is_empty(), supported, "{argument}");
                }
            }

            #[test]
            fn tuple_trait_arguments_are_non_targeting() {
                super::super::assert_trait_path_non_targeting("From<(u8, u8)>");
            }

            #[test]
            fn non_final_generic_path_segments_are_non_targeting() {
                super::super::assert_trait_path_non_targeting("From<Outer<T>::Inner>");
            }

            #[test]
            fn parenthesized_trait_arguments_are_rejected_before_indexing() {
                let error = Index::parse(
                    "struct Target; impl Fn() for Target {}",
                    &unix_configuration(),
                )
                .expect_err("the Rust file parser must reject this impl owner shape");

                assert!(matches!(error, Error::Parse { .. }));
            }

            #[test]
            fn nested_parenthesized_trait_arguments_fail_closed_at_parser_boundary() {
                let error = Index::parse(
                    "#![allow(bare_trait_objects)]\n\
                     struct Target;\n\
                     trait Convert<T: ?Sized> { fn convert(); }\n\
                     impl Convert<Fn(u8)> for Target {\n\
                         fn convert() {}\n\
                     }\n\
                     impl Convert<Fn(u16)> for Target {\n\
                         fn convert() {}\n\
                     }\n",
                    &unix_configuration(),
                );
                assert!(matches!(error, Err(Error::Parse { .. })));
            }

            #[test]
            fn recursive_projection_rejects_a_parenthesized_path_node() {
                let mut path = syn::parse_str::<syn::Path>("Convert<Fn>")
                    .expect("the nominal scaffold must parse");
                let outer = path.segments.last_mut().expect("Convert must exist");
                if let syn::PathArguments::AngleBracketed(arguments) = &mut outer.arguments
                    && let Some(syn::GenericArgument::Type(syn::Type::Path(argument))) =
                        arguments.args.first_mut()
                {
                    let mut inputs = Punctuated::new();
                    inputs.push(syn::NamedArg {
                        attrs: Vec::new(),
                        name: None,
                        ty: syn::parse_str("u8").expect("the input type must parse"),
                    });
                    argument
                        .path
                        .segments
                        .last_mut()
                        .expect("Fn must exist")
                        .arguments =
                        syn::PathArguments::Parenthesized(syn::ParenthesizedGenericArguments {
                            paren_token: Paren::default(),
                            inputs,
                            output: syn::ReturnType::Default,
                        });
                }

                assert!(matches!(
                    trait_path_projection(&path, &syn::Generics::default(), &[]),
                    TraitPathProjection::Unsupported
                ));
            }

            #[test]
            fn recursive_argument_count_is_bounded_before_source_rendering() {
                let nested = |nodes: usize| {
                    (1..nodes).fold("T".to_owned(), |inner, index| {
                        format!("Node{index}<{inner}>")
                    })
                };
                let accepted_trait = format!("Convert<{}>", nested(MAX_TRAIT_ARGUMENTS));
                let accepted_source = format!(
                    "struct Target; impl {accepted_trait} for Target {{ fn convert() {{}} }}"
                );
                let accepted = Index::parse(&accepted_source, &unix_configuration())
                    .expect("the recursive argument-count ceiling must index");

                assert_eq!(
                    function(
                        &accepted,
                        &format!("<{accepted_trait} for Target>::convert")
                    )
                    .identity
                    .qualified(),
                    format!("<{accepted_trait} for Target>::convert")
                );

                let refused_source = format!(
                    "struct Target; impl Convert<{}> for Target {{ fn convert() {{}} }}",
                    nested(MAX_TRAIT_ARGUMENTS + 1)
                );
                let refused = Index::parse(&refused_source, &unix_configuration())
                    .expect("the over-bound trait path remains valid Rust syntax");
                let descriptions = refused
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::ModuleLevel { description, .. }
                            if description.contains("trait generic argument count") =>
                        {
                            Some(description.as_str())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();

                assert!(refused.functions().is_empty());
                assert_eq!(
                    descriptions,
                    ["impl block with trait generic argument count is 17, above the limit of 16"]
                );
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
            fn refuses_an_invalid_crate_root_predicate() {
                let error = Index::parse(
                    "#![cfg(mystery())]\npub fn chosen() {}",
                    &unix_configuration(),
                )
                .expect_err("an unsupported root predicate must refuse");
                assert_eq!(
                    error,
                    Error::Gate {
                        source: config::Error::Predicate {
                            detail: "unsupported predicate head \"mystery\"".to_owned(),
                        },
                    }
                );
            }

            #[test]
            fn crate_root_gates_apply_to_every_function() {
                for (attribute, expected) in [
                    ("#![cfg(all())]", Activity::Active),
                    ("#![cfg(any())]", Activity::Inactive),
                    ("#![cfg(custom)]", Activity::Unknown),
                    ("#![cfg_attr(all(), cfg(any()))]", Activity::Inactive),
                ] {
                    let source = format!(
                        "{attribute}\npub fn chosen() {{}}\nmod nested {{ pub fn inside() {{}} }}"
                    );
                    let index = Index::parse(&source, &unix_configuration())
                        .expect("the crate-root fixture must index");
                    assert_eq!(index.functions().len(), 2);
                    for indexed in index.functions() {
                        assert_eq!(indexed.activity, expected, "{attribute}");
                    }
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
            fn references_classify_extended_referent_identifiers() {
                for (trait_name, expected) in [
                    ("From<&r#type>", true),
                    ("From<&'a mut r#type>", true),
                    ("From<&'a mut Input>", false),
                ] {
                    let identity = Identity {
                        module_path: Vec::new(),
                        owner: Owner::Trait {
                            trait_name: trait_name.to_owned(),
                            type_name: "Type".to_owned(),
                        },
                        name: "run".to_owned(),
                    };
                    assert_eq!(identity.has_extended_identifier(), expected);
                }
            }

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
        mod standard_entrypoint {
            use crate::source::config::Configuration;
            use crate::source::index::Index;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn follows_generated_conditional_suppression(enabled in any::<bool>(), suppress in any::<bool>()) {
                    let predicate = if enabled { "all()" } else { "any()" };
                    let attribute = if suppress { "no_main" } else { "allow(dead_code)" };
                    let source = format!("#![cfg_attr({predicate}, {attribute})]\nfn main() {{}}");
                    let configuration = Configuration::new(&[], &[], &[]).expect("valid configuration");
                    let index = Index::parse(&source, &configuration).expect("valid source must index");
                    prop_assert_eq!(index.standard_entrypoint(), !(enabled && suppress));
                }
            }
        }

        mod parse {
            use crate::model::function::{MAX_TRAIT_ARGUMENTS, TraitPath};
            use crate::source::config::{self, Configuration};
            use crate::source::index::{
                Activity, Error, Index, TraitPathProjection, has_ambiguous_const_spelling,
                has_extended_identifier, trait_path_projection, type_path_text,
            };
            use core::slice;
            use proptest::{collection, prelude::*};
            use syn::Type;
            use syn::punctuated::Punctuated;
            use syn::token::Paren;

            proptest! {
                #[test]
                fn refuses_generated_invalid_crate_root_predicates(suffix in "[a-z]{1,8}") {
                    let name = format!("unknown_{suffix}");
                    let source = format!("#![cfg({name}())]\npub fn chosen() {{}}");
                    let configuration = Configuration::new(&[], &[], &[])
                        .expect("the empty configuration must validate");
                    let error = Index::parse(&source, &configuration)
                        .expect_err("unsupported generated root predicates must refuse");
                    prop_assert_eq!(error, Error::Gate {
                        source: config::Error::Predicate {
                            detail: format!("unsupported predicate head \"{name}\""),
                        },
                    });
                }
            }

            proptest! {
                #[test]
                fn inherits_generated_crate_root_gates(
                    root_enabled in any::<bool>(),
                    inner_enabled in any::<bool>(),
                ) {
                    let root = if root_enabled { "all()" } else { "any()" };
                    let inner = if inner_enabled { "all()" } else { "any()" };
                    let source = format!(
                        "#![cfg({root})]\npub fn outer() {{}}\nmod nested {{ #[cfg({inner})] pub fn inner() {{}} }}"
                    );
                    let configuration = Configuration::new(&[], &[], &[])
                        .expect("the empty configuration must validate");
                    let index = Index::parse(&source, &configuration)
                        .expect("generated crate gates must index");
                    let functions = index.functions();
                    prop_assert_eq!(functions.len(), 2);
                    for (function, enabled) in functions.iter().zip([
                        root_enabled,
                        root_enabled && inner_enabled,
                    ]) {
                        let expected = if enabled { Activity::Active } else { Activity::Inactive };
                        prop_assert_eq!(function.activity, expected);
                    }
                }
            }

            fn source_type_path() -> impl Strategy<Value = String> {
                collection::vec("[A-Z][A-Za-z0-9_]{0,7}", 1..=4)
                    .prop_map(|segments| segments.join("::"))
            }

            fn source_nominal_path() -> BoxedStrategy<String> {
                let max_depth = u32::try_from(MAX_TRAIT_ARGUMENTS)
                    .expect("the source argument ceiling must fit the strategy depth");
                source_type_path()
                    .prop_recursive(max_depth, max_depth, 3, |inner| {
                        (
                            source_type_path(),
                            collection::vec(inner, 1..=MAX_TRAIT_ARGUMENTS),
                        )
                            .prop_map(|(path, arguments)| {
                                format!("{path}<{}>", arguments.join(","))
                            })
                    })
                    .prop_filter(
                        "the recursive argument forest fits the source ceiling",
                        |text| {
                            text.bytes()
                                .filter(|byte| matches!(*byte, b'<' | b','))
                                .count()
                                <= MAX_TRAIT_ARGUMENTS
                        },
                    )
                    .boxed()
            }

            fn unsupported_trait_path() -> BoxedStrategy<String> {
                prop_oneof![
                    Just("From<>".to_owned()),
                    (0..=u16::MAX).prop_map(|value| format!("Array<{value}>")),
                    "[A-Z][A-Za-z0-9_]{0,7}".prop_map(|name| format!("Iterator<Item={name}>")),
                    Just("From<<Type as Trait>::Associated>".to_owned()),
                    "[A-Z][A-Za-z0-9_]{0,7}".prop_map(|name| format!("From<&({name},{name})>")),
                    Just("From<[u8;3]>".to_owned()),
                    Just("From<*const u8>".to_owned()),
                    Just("From<[u8]>".to_owned()),
                    Just("From<fn()>".to_owned()),
                    Just("From<dyn Trait>".to_owned()),
                    ("[A-Z][A-Za-z0-9_]{0,7}", "[A-Z][A-Za-z0-9_]{0,7}")
                        .prop_map(|(left, right)| format!("From<({left},{right})>")),
                    "[A-Z][A-Za-z0-9_]{0,7}".prop_map(|name| format!("From<Outer<{name}>::Inner>")),
                ]
                .boxed()
            }

            fn indexed_trait_projection(text: &str) -> Option<String> {
                let source =
                    format!("struct Target; impl {text} for Target {{ fn convert() {{}} }}");
                let index = Index::parse(&source, &unix_configuration())
                    .expect("the generated trait path must remain valid Rust syntax");
                index
                    .functions()
                    .first()
                    .map(|function| function.identity.qualified())
            }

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
                fn impl_header_ranges_do_not_include_method_bodies(suffix in "[a-z]{1,8}") {
                    let header = "#[allow(dead_code)]\nimpl<'life> Convert<&'life Input> for Target {\n    #![allow(unused)]";
                    let source = format!("{header}\n    fn first_{suffix}() {{}}\n    fn second_{suffix}() {{}}\n}}\nfn free_{suffix}() {{}}\n");
                    let index = Index::parse(&source, &unix_configuration())
                        .expect("the generated impl must parse");
                    for found in index.functions() {
                        let expected = if found.identity.name.starts_with("free_") { None } else { Some(header) };
                        prop_assert_eq!(found.impl_header.clone().and_then(|span| source.get(span)), expected);
                        let method = format!("fn {}() {{}}", found.identity.name);
                        prop_assert_eq!(source.get(found.span.clone()), Some(method.as_str()));
                    }
                }

                #[test]
                fn every_generated_source_nominal_path_round_trips_through_the_model(
                    text in source_nominal_path(),
                ) {
                    let projected = indexed_trait_projection(&text)
                        .expect("the bounded nominal source path must index");
                    let expected = format!("<{text} for Target>::convert");
                    let modeled = TraitPath::parse(&text)
                        .expect("the source projection must inhabit the model grammar");

                    prop_assert_eq!(projected, expected);
                    prop_assert_eq!(modeled.to_string(), text);
                }

                #[test]
                fn every_generated_reference_and_lifetime_round_trips_through_the_model(
                    name in "[A-Z][A-Za-z0-9_]{0,7}",
                    lifetime in prop_oneof![Just("'static".to_owned()), Just("'_".to_owned()), "'life[a-z0-9]{0,7}"],
                    depth in usize::MIN..=5,
                ) {
                    for reference in [
                        "&".to_owned(),
                        "&mut ".to_owned(),
                        format!("&{lifetime} "),
                        format!("&{lifetime} mut "),
                    ] {
                        let argument = format!("{}{name}", reference.repeat(depth));
                        let text = format!("Convert<{lifetime},Wrapper<{argument}>>");
                        let projected = indexed_trait_projection(&text)
                            .expect("the bounded reference source path must index");
                        let modeled = TraitPath::parse(&text)
                            .expect("the source projection must inhabit the model grammar");
                        prop_assert_eq!(projected, format!("<{text} for Target>::convert"));
                        prop_assert_eq!(modeled.to_string(), text);
                    }
                }

                #[test]
                fn reference_budget_boundaries_match_the_model(
                    name in "[A-Z][A-Za-z0-9_]{0,7}",
                    lifetime in "'life[a-z0-9]{0,7}",
                ) {
                    for marker in ["&", "&mut "] {
                        for (argument, supported) in [
                            (format!("{}{name}", marker.repeat(15)), true),
                            (format!("{}{name}", marker.repeat(MAX_TRAIT_ARGUMENTS)), false),
                            (format!("&{lifetime} {}{name}", marker.repeat(13)), true),
                            (format!("&{lifetime} {}{name}", marker.repeat(14)), false),
                            (format!("{}&{lifetime} {name}", marker.repeat(15)), false),
                            (format!("{}{lifetime}", format!("{lifetime},").repeat(MAX_TRAIT_ARGUMENTS)), false),
                        ] {
                            let text = format!("Convert<{argument}>");
                            let path = syn::parse_str::<syn::Path>(&text)
                                .expect("the generated budget witness must parse");
                            let projection = trait_path_projection(&path, &syn::Generics::default(), &[]);
                            if supported {
                                prop_assert!(matches!(&projection, TraitPathProjection::Supported(rendered) if rendered == &text));
                                prop_assert_eq!(TraitPath::parse(&text).expect("the model must accept the boundary").to_string(), text);
                            } else {
                                prop_assert!(matches!(projection, TraitPathProjection::TooManyArguments { length } if length == MAX_TRAIT_ARGUMENTS + 1), "the first excess node must refuse");
                                prop_assert!(TraitPath::parse(&text).is_err());
                            }
                        }
                    }
                }

                #[test]
                fn every_generated_excluded_source_shape_is_non_targeting(
                    text in unsupported_trait_path(),
                ) {
                    prop_assert_eq!(indexed_trait_projection(&text), None);
                }

                #[test]
                fn every_generated_const_parameter_ambiguity_fails_closed(
                    suffix in "[A-Za-z0-9]{0,7}",
                ) {
                    let const_name = format!("Const{suffix}");
                    let type_name = format!("Type{suffix}");
                    let block = syn::parse_str::<syn::ItemImpl>(&format!(
                        "impl<const {const_name}: usize> Convert<{type_name}> for Target {{}}"
                    ))
                    .expect("the generated generic impl must parse");
                    let path = |text: &str| {
                        syn::parse_str::<syn::TypePath>(text)
                            .expect("the generated type path must parse")
                            .path
                    };

                    prop_assert!(has_ambiguous_const_spelling(
                        &path(&const_name),
                        &block.generics,
                        &[],
                    ));
                    prop_assert!(has_ambiguous_const_spelling(
                        &path(&const_name),
                        &syn::Generics::default(),
                        slice::from_ref(&const_name),
                    ));
                    for distinct_type in [
                        type_name,
                        format!("::{const_name}"),
                        format!("module::{const_name}"),
                        format!("{const_name}<Type>"),
                    ] {
                        prop_assert!(!has_ambiguous_const_spelling(
                            &path(&distinct_type),
                            &block.generics,
                            &[],
                        ));
                    }

                    let source = format!(
                        "type {const_name}=u8; struct Target<const VALUE: usize>; \
                         impl<const {const_name}: usize> Convert<{const_name}> \
                         for Target<{{ {const_name} }}> {{ fn convert() {{}} }}"
                    );
                    let index = Index::parse(&source, &unix_configuration())
                        .expect("the generated const-parameter trait path must parse");
                    prop_assert!(index.functions().is_empty());
                }

                #[test]
                fn every_generated_parenthesized_path_node_fails_closed(
                    suffix in "[A-Za-z0-9]{0,7}",
                ) {
                    let mut path = syn::parse_str::<syn::Path>("Convert<Fn>")
                        .expect("the nominal scaffold must parse");
                    let outer = path.segments.last_mut().expect("Convert must exist");
                    if let syn::PathArguments::AngleBracketed(arguments) = &mut outer.arguments
                        && let Some(syn::GenericArgument::Type(syn::Type::Path(argument))) =
                            arguments.args.first_mut()
                    {
                        let mut inputs = Punctuated::new();
                        inputs.push(syn::NamedArg {
                            attrs: Vec::new(),
                            name: None,
                            ty: syn::parse_str(&format!("Type{suffix}"))
                                .expect("the generated input type must parse"),
                        });
                        argument
                            .path
                            .segments
                            .last_mut()
                            .expect("Fn must exist")
                            .arguments = syn::PathArguments::Parenthesized(
                            syn::ParenthesizedGenericArguments {
                                paren_token: Paren::default(),
                                inputs,
                                output: syn::ReturnType::Default,
                            },
                        );
                    }

                    prop_assert!(matches!(
                        trait_path_projection(&path, &syn::Generics::default(), &[]),
                        TraitPathProjection::Unsupported
                    ));
                }

                #[test]
                fn every_generated_module_shape_preserves_parser_only_refusal(
                    suffix in "[A-Za-z0-9]{0,7}",
                ) {
                    let module_name = format!("module_{suffix}");
                    let invalid = format!("fn broken_{suffix}(");
                    prop_assert!(Index::parse(&invalid, &unix_configuration()).is_err());
                    for unsupported_gate in [
                        format!(
                            "#[cfg(version(\"1.70\"))] fn gated_{suffix}() {{}}"
                        ),
                        format!(
                            "#[cfg(version(\"1.70\"))] mod gated_{suffix} {{}}"
                        ),
                    ] {
                        prop_assert!(
                            Index::parse(&unsupported_gate, &unix_configuration()).is_err()
                        );
                    }

                    let source = format!(
                        "#![allow(dead_code)]\n\
                         macro_rules! marker {{ () => {{}} }}\n\
                         marker!();\n\
                         #[cfg(test)] mod tests {{}}\n\
                         mod external;\n\
                         const OUTER: usize = 1;\n\
                         mod {module_name} {{\n\
                             use super::OUTER;\n\
                             fn free() {{}}\n\
                             struct Target;\n\
                             impl Convert<Outer<OUTER>> for Target {{\n\
                                 fn convert() {{}}\n\
                             }}\n\
                         }}"
                    );
                    let index = Index::parse(&source, &unix_configuration())
                        .expect("the generated module matrix must parse");
                    let identities = index
                        .functions()
                        .into_iter()
                        .map(|function| function.identity.qualified())
                        .collect::<Vec<_>>();
                    prop_assert_eq!(identities, [format!("{module_name}::free")]);
                }

                #[test]
                fn every_generated_sibling_pair_retains_source_order(
                    left in "[A-Z][A-Za-z0-9_]{0,7}",
                    right in "[A-Z][A-Za-z0-9_]{0,7}",
                ) {
                    let text = format!("Convert<{left},{right}>");

                    prop_assert_eq!(
                        indexed_trait_projection(&text),
                        Some(format!("<{text} for Target>::convert")),
                    );
                }

                #[test]
                fn every_generated_node_above_the_ceiling_is_non_targeting(
                    suffix in "[A-Z][A-Za-z0-9_]{0,7}",
                ) {
                    let nested = (1..=MAX_TRAIT_ARGUMENTS).fold(suffix, |inner, index| {
                        format!("Node{index}<{inner}>")
                    });
                    let text = format!("Convert<{nested}>");

                    prop_assert_eq!(indexed_trait_projection(&text), None);
                }

                #[test]
                fn exercises_every_impl_owner_and_path_boundary(
                    suffix in "[A-Z][A-Za-z0-9]{0,7}",
                ) {
                    let path_cases = [
                        ("From", Some("From")),
                        ("From<process::Error>", Some("From<process::Error>")),
                        ("Convert<source::Error,target::Error>", Some("Convert<source::Error,target::Error>")),
                        ("From<Vec<u8>>", Some("From<Vec<u8>>")),
                        (
                            "TryFrom<Dag<NestedWorkflow<T>>>",
                            Some("TryFrom<Dag<NestedWorkflow<T>>>")
                        ),
                        ("From<<Type as Trait>::Assoc>", None),
                        ("Borrow<'a>", Some("Borrow<'a>")),
                        ("Array<3>", None),
                        ("Iterator<Item = u8>", None),
                        ("From<&u8>", Some("From<&u8>")),
                        ("From<(u8,u8)>", None),
                        ("From<Outer<T>::Inner>", None),
                    ];
                    for (text, expected) in path_cases {
                        let rendered = indexed_trait_projection(text);
                        let expected_identity =
                            expected.map(|path| format!("<{path} for Target>::convert"));
                        prop_assert_eq!(rendered, expected_identity);
                    }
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
