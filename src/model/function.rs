//! Rust function identity (ARCHITECTURE Section 4.2).
//!
//! IDEA Section 5.2 forbids source locations, display strings, and
//! mutant names from serving as canonical identity, so identity here
//! is a structured key — Cargo target, module path, owner, and item
//! name — and the file and span ride alongside it as evidence. The
//! key is what deduplication, ordering, and task identity read; every
//! rendering is a projection of it.
//!
//! Several invariants are carried by shape. A fully qualified name is
//! a sequence of identifiers rather than a string, so a name can
//! never carry a separator, a space, or a filterset metacharacter. A
//! function's owned span is a start plus a positive length, so an
//! inverted or empty span is unrepresentable and the constructor only
//! has to refuse an end past the carrier. A function's kind is read
//! off its owner rather than stored beside it, so a free function
//! claiming to be an inherent method cannot be spelled. Configuration
//! activity carries its evidence only in the two cases that refuse,
//! so an inactive verdict without a predicate to explain it is
//! likewise unrepresentable.
//!
//! One invariant has no constructive shape and is therefore checked:
//! a verification target must be active under the effective build
//! configuration. The check lives in [`crate::model::function::TargetFunction::new`], and no
//! other path builds the type, so a later stage cannot plan a task
//! against a function that is not compiled.

#![expect(
    clippy::implicit_return,
    reason = "the model uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible parsing is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from identifier to target set"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 4.2 names these types; the model keeps the documented spelling"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::discover::spans::BinaryEntrypointProof;
use crate::model::repository::RepositoryPath;
use crate::source::config::Activity;
use core::error;
use core::fmt;
use core::fmt::Write as _;
use core::iter;
use core::num::NonZeroU32;
use std::collections::BTreeMap;

/// The greatest accepted length of one identifier, in bytes.
/// Estimated: rustc imposes no limit, but an identifier this long is
/// generated rather than written.
pub const MAX_IDENTIFIER_BYTES: usize = 255;

/// The greatest accepted number of components in one module or type
/// path. Estimated from the deepest nesting a reviewed crate carries.
pub const MAX_PATH_COMPONENTS: usize = 32;

/// The greatest accepted number of generic type-path arguments on one trait.
/// Estimated from ordinary standard-library conversion traits; a larger list
/// is generated rather than reviewed source.
pub const MAX_TRAIT_ARGUMENTS: usize = 16;

/// The greatest accepted length of one package or target name, in
/// bytes. Estimated: crates.io caps published names well below this.
pub const MAX_CRATE_NAME_BYTES: usize = 64;

/// The greatest accepted length of one predicate rendering, in bytes.
pub const MAX_PREDICATE_BYTES: usize = 512;

/// One failure while parsing or composing function identity.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the function-identity refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// An entrypoint category was attached to a non-entrypoint identity.
    InvalidEntrypoint {
        /// The rejected function identity.
        function: String,
    },
    /// A value was empty where the domain requires content.
    Empty {
        /// The domain that requires content.
        domain: &'static str,
    },
    /// A value exceeded its recorded upper bound.
    TooLong {
        /// The domain that carries the bound.
        domain: &'static str,
        /// The bound.
        limit: usize,
        /// The rejected size.
        length: usize,
    },
    /// A value's characters lie outside its grammar.
    Malformed {
        /// The domain that carries the grammar.
        domain: &'static str,
        /// The rendered reason the value is outside the grammar.
        detail: String,
    },
    /// A source span would end past the addressable source carrier.
    SpanOverflow {
        /// The span's start offset.
        start: u32,
        /// The span's length.
        length: u32,
    },
    /// A function is not compiled under the effective build
    /// configuration, so verifying it would be vacuous.
    NotActive {
        /// The refused function's qualified rendering.
        function: String,
        /// The evaluated configuration outcome.
        activity: CfgActivity,
    },
    /// Two targets share one structured identity but disagree about
    /// the source they occupy.
    IdentityConflict {
        /// The shared identity's qualified rendering.
        function: String,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty { domain } => write!(f, "{domain} must not be empty"),
            Self::TooLong {
                domain,
                limit,
                length,
            } => write!(f, "{domain} is {length}, above the limit of {limit}"),
            Self::Malformed { domain, detail } => {
                write!(f, "{domain} is malformed: {detail}")
            }
            Self::SpanOverflow { start, length } => write!(
                f,
                "a span starting at {start} with length {length} ends past the source carrier"
            ),
            Self::InvalidEntrypoint { function } => {
                write!(f, "{function} is not a root binary entrypoint")
            }
            Self::NotActive { function, activity } => write!(
                f,
                "{function} is {} under the effective build configuration",
                activity.describe()
            ),
            Self::IdentityConflict { function } => {
                write!(f, "two targets named {function} occupy different source")
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// One Rust identifier.
///
/// The grammar is the ASCII subset rustc accepts without a raw
/// prefix. Non-ASCII identifiers and raw identifiers are refused
/// rather than approximated, because an identifier that renders
/// ambiguously would break the exact test-name projection of IDEA
/// Section 5.3.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Identifier(String);

impl Identifier {
    /// Parses one identifier.
    ///
    /// # Errors
    ///
    /// Returns an error when the text is empty, longer than
    /// [`MAX_IDENTIFIER_BYTES`], starts with a digit, or holds a
    /// character outside the ASCII identifier grammar.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Err(Error::Empty {
                domain: "identifier",
            });
        }
        if text.len() > MAX_IDENTIFIER_BYTES {
            return Err(Error::TooLong {
                domain: "identifier length",
                limit: MAX_IDENTIFIER_BYTES,
                length: text.len(),
            });
        }
        if let Some(refused) = text
            .chars()
            .find(|character| !character.is_ascii_alphanumeric() && *character != '_')
        {
            return Err(Error::Malformed {
                domain: "identifier",
                detail: format!("character {refused:?} is not allowed in an identifier"),
            });
        }
        if text.starts_with(|character: char| character.is_ascii_digit()) {
            return Err(Error::Malformed {
                domain: "identifier",
                detail: "an identifier does not start with a digit".to_owned(),
            });
        }
        Ok(Self(text.to_owned()))
    }

    /// The identifier text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Identifier {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One logical module path from a Cargo target's root.
///
/// The root module has no components, so the empty path is a valid
/// inhabitant here, unlike a filesystem path.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModulePath(Vec<Identifier>);

impl ModulePath {
    /// Builds one module path.
    ///
    /// # Errors
    ///
    /// Returns an error when the path carries more than
    /// [`MAX_PATH_COMPONENTS`] components.
    #[inline]
    pub fn new(components: Vec<Identifier>) -> Result<Self, Error> {
        if components.len() > MAX_PATH_COMPONENTS {
            return Err(Error::TooLong {
                domain: "module path depth",
                limit: MAX_PATH_COMPONENTS,
                length: components.len(),
            });
        }
        Ok(Self(components))
    }

    /// Parses a `::`-joined module path; the empty text is the root.
    ///
    /// # Errors
    ///
    /// Returns an error when a component is outside
    /// [`Identifier`]'s grammar or the path is too deep.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Self::new(Vec::new());
        }
        let components = text
            .split("::")
            .map(Identifier::parse)
            .collect::<Result<Vec<Identifier>, Error>>()?;
        Self::new(components)
    }

    /// The components in order.
    #[inline]
    #[must_use]
    pub fn components(&self) -> &[Identifier] {
        &self.0
    }

    /// Whether this path is the target's root module.
    #[inline]
    #[must_use]
    pub const fn is_root(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for ModulePath {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut components = self.0.iter();
        match components.next() {
            None => Ok(()),
            Some(first) => {
                write!(f, "{first}")?;
                for component in components {
                    write!(f, "::{component}")?;
                }
                Ok(())
            }
        }
    }
}

/// One non-generic type path, which always names at least one segment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TypePath {
    /// The first segment, which always exists.
    head: Identifier,
    /// The remaining segments in order.
    tail: Vec<Identifier>,
}

impl TypePath {
    /// Parses a `::`-joined non-generic type path.
    ///
    /// # Errors
    ///
    /// Returns an error when the path is empty, too deep, or holds a
    /// segment outside [`Identifier`]'s grammar.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        // Splitting at the first separator keeps the head total: text
        // carrying no separator is its own head, so there is no empty
        // segment sequence left for the head to refuse.
        let (first, rest) = text
            .split_once("::")
            .map_or((text, None), |(before, after)| (before, Some(after)));
        let head = Identifier::parse(first)?;
        let tail = rest
            .into_iter()
            .flat_map(|remainder| remainder.split("::"))
            .map(Identifier::parse)
            .collect::<Result<Vec<Identifier>, Error>>()?;
        if tail.len() >= MAX_PATH_COMPONENTS {
            return Err(Error::TooLong {
                domain: "type path depth",
                limit: MAX_PATH_COMPONENTS,
                length: tail.len().wrapping_add(1),
            });
        }
        Ok(Self { head, tail })
    }

    /// The segments in order, starting with the head.
    #[inline]
    pub fn segments(&self) -> impl Iterator<Item = &Identifier> {
        iter::once(&self.head).chain(self.tail.iter())
    }
}

impl fmt::Display for TypePath {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.head)?;
        for segment in &self.tail {
            write!(f, "::{segment}")?;
        }
        Ok(())
    }
}

/// One nominal path whose generic arguments attach only to its final segment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct NominalPath {
    /// The named carrier before its final generic arguments.
    path: TypePath,
    /// Ordered arguments retained in exact identity.
    arguments: Vec<TraitArgument>,
}

/// Generic lifetimes are distinct from types, including reference referents.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum TraitArgument {
    /// A supported type argument.
    Type(TypeArgument),
    /// An explicit lifetime spelling without its apostrophe.
    Lifetime(Identifier),
}

/// The supported type grammar excludes tuples and other structural types.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum TypeArgument {
    /// A named type with optional generic arguments.
    Nominal(NominalPath),
    /// A shared or mutable borrow of another supported type.
    Reference {
        /// Whether the borrow is mutable.
        mutable: bool,
        /// Explicit spelling, or an elided lifetime.
        lifetime: Option<Identifier>,
        /// The borrowed type.
        referent: Box<Self>,
    },
}

/// Charges one retained node before parsing or allocating its children.
const fn charge_argument(argument_count: &mut usize) -> Result<(), Error> {
    let length = argument_count.wrapping_add(1);
    if length > MAX_TRAIT_ARGUMENTS {
        return Err(Error::TooLong {
            domain: "trait generic argument count",
            limit: MAX_TRAIT_ARGUMENTS,
            length,
        });
    }
    *argument_count = length;
    Ok(())
}

/// Validates a lifetime spelling without adding semantic name resolution.
fn parse_lifetime(text: &str) -> Result<Identifier, Error> {
    let identifier = Identifier::parse(text)?;
    if text != "_" && text != "static" && syn::parse_str::<syn::Ident>(text).is_err() {
        return Err(Error::Malformed {
            domain: "lifetime",
            detail: "a named lifetime cannot be a Rust keyword".to_owned(),
        });
    }
    Ok(identifier)
}

/// Parses ordered generic arguments under one shared allocation budget.
fn parse_arguments(
    text: Option<&str>,
    argument_count: &mut usize,
) -> Result<Vec<TraitArgument>, Error> {
    let mut arguments = Vec::new();
    let mut cursor = text;
    while let Some(argument) = next_nominal_argument(&mut cursor)? {
        let parsed = if let Some(lifetime) = argument.strip_prefix('\'') {
            charge_argument(argument_count)?;
            TraitArgument::Lifetime(parse_lifetime(lifetime)?)
        } else {
            TraitArgument::Type(parse_type_argument(argument, argument_count)?)
        };
        arguments.push(parsed);
    }
    Ok(arguments)
}

/// Parses a supported type without admitting a lifetime as a referent.
fn parse_type_argument(text: &str, argument_count: &mut usize) -> Result<TypeArgument, Error> {
    charge_argument(argument_count)?;
    if let Some(after_reference) = text.strip_prefix('&') {
        let (lifetime, referent) = if let Some(explicit) = after_reference.strip_prefix('\'') {
            let (name, referent) = explicit.split_once(' ').ok_or_else(|| Error::Malformed {
                domain: "reference lifetime",
                detail: "an explicit lifetime is followed by a space and referent".to_owned(),
            })?;
            charge_argument(argument_count)?;
            (Some(parse_lifetime(name)?), referent)
        } else {
            (None, after_reference)
        };
        if referent == "mut" {
            return Err(Error::Empty {
                domain: "reference referent",
            });
        }
        let (mutable, referent_type) = referent
            .strip_prefix("mut ")
            .map_or((false, referent), |after_mut| (true, after_mut));
        return Ok(TypeArgument::Reference {
            mutable,
            lifetime,
            referent: Box::new(parse_type_argument(referent_type, argument_count)?),
        });
    }
    let (path, arguments) = nominal_path_parts(text)?;
    Ok(TypeArgument::Nominal(NominalPath {
        path: TypePath::parse(path)?,
        arguments: parse_arguments(arguments, argument_count)?,
    }))
}

/// Visits identifiers without conflating them with reference punctuation.
fn append_argument_segments<'path>(
    argument: &'path TraitArgument,
    segments: &mut Vec<&'path Identifier>,
) {
    match argument {
        TraitArgument::Lifetime(lifetime) => segments.push(lifetime),
        TraitArgument::Type(type_argument) => append_type_segments(type_argument, segments),
    }
}

/// Appends every nominal and lifetime identifier within a supported type.
fn append_type_segments<'path>(
    argument: &'path TypeArgument,
    segments: &mut Vec<&'path Identifier>,
) {
    match argument {
        TypeArgument::Nominal(path) => {
            segments.extend(path.path.segments());
            for nested_argument in &path.arguments {
                append_argument_segments(nested_argument, segments);
            }
        }
        TypeArgument::Reference {
            lifetime, referent, ..
        } => {
            segments.extend(lifetime.iter());
            append_type_segments(referent, segments);
        }
    }
}

/// Projects leading references, stopping at the first nominal carrier.
fn append_carrier_segments(argument: &TypeArgument, segments: &mut Vec<Identifier>) {
    match argument {
        TypeArgument::Nominal(path) => segments.extend(path.path.segments().cloned()),
        TypeArgument::Reference {
            mutable, referent, ..
        } => {
            let marker = if *mutable { "mut_ref" } else { "shared_ref" };
            segments.push(Identifier(marker.to_owned()));
            append_carrier_segments(referent, segments);
        }
    }
}

/// Finds reference or lifetime nodes at any nesting depth.
fn argument_is_extended(argument: &TraitArgument) -> bool {
    match argument {
        TraitArgument::Type(TypeArgument::Nominal(path)) => {
            path.arguments.iter().any(argument_is_extended)
        }
        TraitArgument::Lifetime(_) | TraitArgument::Type(TypeArgument::Reference { .. }) => true,
    }
}

/// Splits one canonical nominal path into its base and raw argument text.
fn nominal_path_parts(text: &str) -> Result<(&str, Option<&str>), Error> {
    let Some((path_text, raw_arguments)) = text.split_once('<') else {
        return Ok((text, None));
    };
    let argument_text = raw_arguments
        .strip_suffix('>')
        .ok_or_else(|| Error::Malformed {
            domain: "trait path",
            detail: "generic arguments end with `>`".to_owned(),
        })?;
    if argument_text.is_empty() {
        return Err(Error::Empty {
            domain: "trait generic arguments",
        });
    }
    Ok((path_text, Some(argument_text)))
}

/// Yields the next top-level nominal argument without allocating a child.
#[expect(
    clippy::single_call_fn,
    reason = "delimiter scanning is separate from recursive argument construction"
)]
fn next_nominal_argument<'text>(
    cursor: &mut Option<&'text str>,
) -> Result<Option<&'text str>, Error> {
    let Some(remainder) = cursor.take() else {
        return Ok(None);
    };
    let mut depth: usize = 0;
    for (relative_offset, character) in remainder.char_indices() {
        match character {
            '<' => depth = depth.wrapping_add(1),
            '>' => {
                let Some(outer_depth) = depth.checked_sub(1) else {
                    return Err(Error::Malformed {
                        domain: "trait path",
                        detail: "generic argument delimiters are balanced".to_owned(),
                    });
                };
                depth = outer_depth;
            }
            ',' if depth == 0 => {
                let (argument, after_argument) = remainder.split_at(relative_offset);
                let (_delimiter, remaining) = after_argument.split_at(character.len_utf8());
                if argument.is_empty() {
                    return Err(Error::Empty {
                        domain: "trait generic arguments",
                    });
                }
                *cursor = Some(remaining);
                return Ok(Some(argument));
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(Error::Malformed {
            domain: "trait path",
            detail: "generic argument delimiters are balanced".to_owned(),
        });
    }
    if remainder.is_empty() {
        return Err(Error::Empty {
            domain: "trait generic arguments",
        });
    }
    Ok(Some(remainder))
}

/// Renders one validated nominal path.
fn write_nominal_path(
    formatter: &mut fmt::Formatter<'_>,
    path: &TypePath,
    arguments: &[TraitArgument],
) -> fmt::Result {
    write!(formatter, "{path}")?;
    let mut remaining_arguments = arguments.iter();
    if let Some(first) = remaining_arguments.next() {
        write!(formatter, "<")?;
        write_argument(formatter, first)?;
        for argument in remaining_arguments {
            write!(formatter, ",")?;
            write_argument(formatter, argument)?;
        }
        write!(formatter, ">")?;
    }
    Ok(())
}

/// Renders an argument in the canonical syntax accepted by the model.
fn write_argument(formatter: &mut fmt::Formatter<'_>, argument: &TraitArgument) -> fmt::Result {
    match argument {
        TraitArgument::Lifetime(lifetime) => write!(formatter, "'{lifetime}"),
        TraitArgument::Type(type_argument) => write_type_argument(formatter, type_argument),
    }
}

/// Renders a supported type, preserving reference qualifiers.
fn write_type_argument(formatter: &mut fmt::Formatter<'_>, argument: &TypeArgument) -> fmt::Result {
    match argument {
        TypeArgument::Nominal(path) => write_nominal_path(formatter, &path.path, &path.arguments),
        TypeArgument::Reference {
            mutable,
            lifetime,
            referent,
        } => {
            write!(formatter, "&")?;
            if let Some(explicit) = lifetime {
                write!(formatter, "'{explicit} ")?;
            }
            if *mutable {
                write!(formatter, "mut ")?;
            }
            write_type_argument(formatter, referent)
        }
    }
}

/// One trait path with zero or more bounded recursive nominal arguments.
///
/// The base path and every recursive argument remain structurally separate.
/// Contract namespaces project the base and each top-level argument carrier;
/// nested arguments remain only in this exact identity. Distinct identities
/// with equal or ancestor-related projections are refused before execution.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TraitPath {
    /// The trait's own path.
    path: TypePath,
    /// The trait's recursive nominal arguments in source order.
    arguments: Vec<TraitArgument>,
}

impl TraitPath {
    /// Parses a trait path with optional bounded recursive nominal arguments.
    ///
    /// # Errors
    ///
    /// Returns an error when the base path or an argument is invalid, an
    /// argument is empty, delimiters are malformed, or the recursive argument
    /// count exceeds [`MAX_TRAIT_ARGUMENTS`].
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        let (path_text, optional_arguments) = nominal_path_parts(text)?;
        let mut argument_count: usize = 0;
        let arguments = parse_arguments(optional_arguments, &mut argument_count)?;
        Ok(Self {
            path: TypePath::parse(path_text)?,
            arguments,
        })
    }

    /// Walks base and argument identifiers in source order, including lifetimes.
    ///
    /// This is not an identity projection: reference markers, mutability, and
    /// the distinction between lifetime and type identifiers are omitted.
    #[inline]
    pub fn segments(&self) -> impl Iterator<Item = &Identifier> {
        let mut segments = self.path.segments().collect::<Vec<_>>();
        for argument in &self.arguments {
            append_argument_segments(argument, &mut segments);
        }
        segments.into_iter()
    }

    /// The base trait identifier segments, excluding generic arguments.
    #[inline]
    pub(crate) fn base_segments(&self) -> impl Iterator<Item = &Identifier> {
        self.path.segments()
    }

    /// The nominal carrier path of each top-level generic argument.
    ///
    /// Nested arguments remain part of this trait's exact structured
    /// identity. Contract namespaces project only these carrier roots; the
    /// collision preflight refuses distinct owners when that projection is
    /// equal or ancestor-related.
    pub(crate) fn argument_carrier_segments(&self) -> impl Iterator<Item = Identifier> {
        let mut segments = Vec::new();
        for argument in &self.arguments {
            if let TraitArgument::Type(type_argument) = argument {
                append_carrier_segments(type_argument, &mut segments);
            }
        }
        segments.into_iter()
    }

    /// Whether this owner requires reference/lifetime-aware evidence.
    #[inline]
    #[must_use]
    pub fn has_extended_arguments(&self) -> bool {
        self.arguments.iter().any(argument_is_extended)
    }

    /// The same trait path with every generic argument projected away.
    #[inline]
    #[must_use]
    pub(crate) fn without_arguments(&self) -> Self {
        Self {
            path: self.path.clone(),
            arguments: Vec::new(),
        }
    }
}

impl fmt::Display for TraitPath {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_nominal_path(f, &self.path, &self.arguments)
    }
}

/// The owner a function hangs from, part of its canonical identity
/// (ARCHITECTURE Section 4.2).
#[expect(
    clippy::exhaustive_enums,
    reason = "the supported owner set is closed by PLAN Stage 0.4: extending it must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Owner {
    /// A free function directly inside its module.
    Free,
    /// A method inside an inherent implementation block.
    Inherent {
        /// The implemented type's path.
        type_path: TypePath,
    },
    /// A method inside a trait implementation block.
    Trait {
        /// The implemented trait's path.
        trait_path: TraitPath,
        /// The implementing type's path.
        type_path: TypePath,
    },
}

impl Owner {
    /// The function kind this owner determines.
    ///
    /// Kind is derived rather than stored, so a kind that disagrees
    /// with its owner cannot be spelled.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> FunctionKind {
        match *self {
            Self::Free => FunctionKind::FreeFunction,
            Self::Inherent { .. } => FunctionKind::InherentMethod,
            Self::Trait { .. } => FunctionKind::TraitMethod,
        }
    }
}

/// The kind of one function (ARCHITECTURE Section 4.2).
///
/// This is a projection of [`Owner`], never an independent field.
#[expect(
    clippy::exhaustive_enums,
    reason = "the kind set is determined by the owner set: extending it must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FunctionKind {
    /// A free function.
    FreeFunction,
    /// An inherent method.
    InherentMethod,
    /// A supported trait method.
    TraitMethod,
}

impl FunctionKind {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::FreeFunction => "free-function",
            Self::InherentMethod => "inherent-method",
            Self::TraitMethod => "trait-method",
        }
    }
}

/// Whether a function signature accepts an explicit runtime input.
///
/// A receiver is an explicit input. Generic type and const parameters are
/// compile-time choices and therefore do not make this shape variable.
#[expect(
    clippy::exhaustive_enums,
    reason = "a signature either has a receiver or value parameter, or it does not"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExplicitInputs {
    /// The signature has no receiver and no value parameter.
    None,
    /// The signature has at least one receiver or value parameter.
    Present,
}

/// The contract surface through which a function is tested, including
/// process contracts for standard binary entrypoints.
#[expect(
    clippy::exhaustive_enums,
    reason = "every admitted contract surface requires explicit handling"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Visibility {
    /// A discovered standard binary entrypoint, verified through its process contract.
    BinaryEntrypoint,
    /// The function is reachable as a public contract.
    PublicContract,
    /// The function is a private implementation detail, tested only
    /// through its module's public contracts.
    PrivateImplementation,
}

impl Visibility {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::BinaryEntrypoint => "binary-entrypoint",
            Self::PublicContract => "public",
            Self::PrivateImplementation => "private",
        }
    }
}

/// One rendered configuration predicate, kept as refusal evidence.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PredicateEvidence(String);

impl PredicateEvidence {
    /// Records one rendered predicate.
    ///
    /// # Errors
    ///
    /// Returns an error when the rendering is empty or longer than
    /// [`MAX_PREDICATE_BYTES`].
    #[inline]
    pub fn new(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Err(Error::Empty {
                domain: "predicate evidence",
            });
        }
        if text.len() > MAX_PREDICATE_BYTES {
            return Err(Error::TooLong {
                domain: "predicate evidence length",
                limit: MAX_PREDICATE_BYTES,
                length: text.len(),
            });
        }
        Ok(Self(text.to_owned()))
    }

    /// The rendered predicate.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PredicateEvidence {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One item's configuration activity under the effective build
/// configuration (ARCHITECTURE Section 4.2).
///
/// Only the two refusing outcomes carry predicate evidence, because
/// only they have something to explain; an active item with a
/// leftover predicate, and an inactive item with nothing to justify
/// it, are both unrepresentable.
#[expect(
    clippy::exhaustive_enums,
    reason = "the three-valued outcome of ARCHITECTURE Section 7.2 is closed: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CfgActivity {
    /// Every gate is proven true; the item is compiled.
    Active,
    /// Some gate is proven false; the item is not compiled.
    Inactive {
        /// The predicate that decided the outcome.
        predicate: PredicateEvidence,
    },
    /// The outcome depends on an atom the evaluator cannot decide.
    Unsupported {
        /// The predicate that could not be decided.
        predicate: PredicateEvidence,
    },
}

impl CfgActivity {
    /// The three-valued outcome the ratified evaluator produces.
    #[inline]
    #[must_use]
    pub const fn outcome(&self) -> Activity {
        match *self {
            Self::Active => Activity::Active,
            Self::Inactive { .. } => Activity::Inactive,
            Self::Unsupported { .. } => Activity::Unknown,
        }
    }

    /// A stable description used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn describe(&self) -> &'static str {
        match *self {
            Self::Active => "active",
            Self::Inactive { .. } => "inactive",
            Self::Unsupported { .. } => "of undecidable activity",
        }
    }
}

/// One Cargo package name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageName(String);

impl PackageName {
    /// Parses one Cargo package name.
    ///
    /// # Errors
    ///
    /// Returns an error when the name is empty, longer than
    /// [`MAX_CRATE_NAME_BYTES`], starts with a character other than
    /// an ASCII letter, or holds a character outside the alphanumeric,
    /// dash, and underscore grammar Cargo accepts.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        crate_name(text, "package name").map(Self)
    }

    /// The name text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PackageName {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One Cargo target name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetName(String);

impl TargetName {
    /// Parses one Cargo target name.
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as
    /// [`PackageName::parse`].
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        crate_name(text, "target name").map(Self)
    }

    /// The name text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TargetName {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The shared package and target name grammar.
fn crate_name(text: &str, domain: &'static str) -> Result<String, Error> {
    if text.is_empty() {
        return Err(Error::Empty { domain });
    }
    if text.len() > MAX_CRATE_NAME_BYTES {
        return Err(Error::TooLong {
            domain,
            limit: MAX_CRATE_NAME_BYTES,
            length: text.len(),
        });
    }
    if let Some(refused) = text
        .chars()
        .find(|character| !character.is_ascii_alphanumeric() && !matches!(*character, '-' | '_'))
    {
        return Err(Error::Malformed {
            domain,
            detail: format!("character {refused:?} is not allowed in a name"),
        });
    }
    if !text.starts_with(|character: char| character.is_ascii_alphabetic()) {
        return Err(Error::Malformed {
            domain,
            detail: "a name starts with an ASCII letter".to_owned(),
        });
    }
    Ok(text.to_owned())
}

/// The kind of Cargo target that can own a production function.
///
/// Test, bench, and example targets carry no production functions, so
/// they are not inhabitants and no later stage has to refuse them.
#[expect(
    clippy::exhaustive_enums,
    reason = "production functions live in library and binary targets only: a third kind must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TargetKind {
    /// The package's library target.
    Library,
    /// One of the package's binary targets.
    Binary,
}

impl TargetKind {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Library => "lib",
            Self::Binary => "bin",
        }
    }
}

/// One Cargo target that owns production functions.
#[expect(
    clippy::exhaustive_structs,
    reason = "a target is exactly its package, name, and kind: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CargoTarget {
    /// The owning package.
    pub package: PackageName,
    /// The target name.
    pub name: TargetName,
    /// The target kind.
    pub kind: TargetKind,
}

impl fmt::Display for CargoTarget {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            package,
            name,
            kind,
        } = self;
        write!(f, "{package}:{}:{name}", kind.name())
    }
}

/// One half-open byte range over a source file.
///
/// The carrier is a start plus a positive length, so an inverted
/// range and an empty range are both unrepresentable and the ordering
/// invariant needs no check. Offsets are `u32`, which bounds an
/// addressable source file at four gibibytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceRange {
    /// The first byte offset.
    start: u32,
    /// The number of bytes, which is never zero.
    length: NonZeroU32,
}

impl SourceRange {
    /// Builds one owned source range.
    ///
    /// # Errors
    ///
    /// Returns an error when the length is zero or the range would
    /// end past the addressable source carrier.
    #[inline]
    pub const fn new(start: u32, length: u32) -> Result<Self, Error> {
        let Some(positive) = NonZeroU32::new(length) else {
            return Err(Error::SpanOverflow { start, length });
        };
        if start.checked_add(length).is_none() {
            return Err(Error::SpanOverflow { start, length });
        }
        Ok(Self {
            start,
            length: positive,
        })
    }

    /// The first byte offset.
    #[inline]
    #[must_use]
    pub const fn start(self) -> u32 {
        self.start
    }

    /// The byte offset one past the last byte.
    #[inline]
    #[must_use]
    pub const fn end(self) -> u32 {
        self.start.wrapping_add(self.length.get())
    }

    /// The number of bytes.
    #[inline]
    #[must_use]
    pub const fn length(self) -> NonZeroU32 {
        self.length
    }

    /// Whether this range shares a byte with another.
    #[inline]
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.start < other.end() && other.start < self.end()
    }
}

impl fmt::Display for SourceRange {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}..{}", self.start, self.end())
    }
}

/// The canonical structured identity of one function (IDEA
/// Section 5.2).
///
/// The key names the target, module path, owner, and item name and
/// nothing else. File and span are deliberately absent, so a
/// function that moved within its file keeps one identity and
/// deduplication cannot be defeated by a span that shifted.
#[expect(
    clippy::exhaustive_structs,
    reason = "the identity components are closed by IDEA Section 5.2: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FunctionKey {
    /// The Cargo target that compiles the function.
    pub target: CargoTarget,
    /// The logical module path from the target's root.
    pub module_path: ModulePath,
    /// The owner the function hangs from.
    pub owner: Owner,
    /// The function's item name.
    pub name: Identifier,
}

impl FunctionKey {
    /// Whether this identity can name a standard binary entrypoint.
    /// Source attributes must separately establish actual admission.
    #[inline]
    #[must_use]
    pub fn has_entrypoint_shape(&self) -> bool {
        self.target.kind == TargetKind::Binary
            && self.module_path.is_root()
            && self.owner == Owner::Free
            && self.name.text() == "main"
    }

    /// The function's kind, read from its owner.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> FunctionKind {
        self.owner.kind()
    }

    /// The owner-qualified display projection: module segments, an
    /// owner segment for methods, and the item name. Same-named
    /// methods on different owners render distinctly.
    #[inline]
    #[must_use]
    pub fn qualified(&self) -> String {
        let mut rendered = String::new();
        if !self.module_path.is_root() {
            write!(&mut rendered, "{}::", self.module_path).unwrap_or_default();
        }
        match &self.owner {
            Owner::Free => {}
            Owner::Inherent { type_path } => {
                write!(&mut rendered, "{type_path}::").unwrap_or_default();
            }
            Owner::Trait {
                trait_path,
                type_path,
            } => {
                write!(&mut rendered, "<{trait_path} for {type_path}>::").unwrap_or_default();
            }
        }
        rendered.push_str(self.name.text());
        rendered
    }
}

/// One function's identity together with the source it occupies
/// (ARCHITECTURE Section 4.2).
///
/// The file and span disambiguate and diagnose; they are never the
/// identity, which is why they sit beside the key rather than inside
/// it.
#[expect(
    clippy::exhaustive_structs,
    reason = "a function identity is exactly its key plus the source it occupies: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FunctionId {
    /// The canonical structured identity.
    pub key: FunctionKey,
    /// The current source file, relative to the repository root.
    pub file: RepositoryPath,
    /// The owned span: outer attributes through closing brace.
    pub span: SourceRange,
}

/// One function that may carry verification tasks.
///
/// The type exists to hold one proof: the function is active under
/// the effective build configuration. IDEA Section 3 makes an
/// inactive or undecidable function a refusal rather than a vacuous
/// pass, so planning accepts this type and nothing wider.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetFunction {
    /// The function's identity and source.
    id: FunctionId,
    /// Whether the function is a public contract or a private detail.
    visibility: Visibility,
    /// Whether the signature accepts an explicit runtime input.
    explicit_inputs: ExplicitInputs,
}

impl TargetFunction {
    /// Accepts one function as a verification target.
    ///
    /// # Errors
    ///
    /// Returns an error when the function is inactive or of
    /// undecidable activity under the effective build configuration.
    #[inline]
    pub fn new(
        id: FunctionId,
        visibility: Visibility,
        explicit_inputs: ExplicitInputs,
        activity: &CfgActivity,
    ) -> Result<Self, Error> {
        if visibility == Visibility::BinaryEntrypoint {
            return Err(Error::InvalidEntrypoint {
                function: id.key.qualified(),
            });
        }
        match *activity {
            CfgActivity::Active => Ok(Self {
                id,
                visibility,
                explicit_inputs,
            }),
            CfgActivity::Inactive { .. } | CfgActivity::Unsupported { .. } => {
                Err(Error::NotActive {
                    function: id.key.qualified(),
                    activity: activity.clone(),
                })
            }
        }
    }

    /// Accepts one source-proven standard binary entrypoint.
    ///
    /// This constructor is crate-private so callers outside source discovery
    /// cannot forge entrypoint admission from a structural key alone.
    ///
    #[inline]
    #[expect(
        clippy::single_call_fn,
        reason = "the opaque source proof keeps entrypoint admission nonforgeable"
    )]
    pub(crate) fn binary_entrypoint(proof: &BinaryEntrypointProof) -> Self {
        Self {
            id: proof.id().clone(),
            visibility: Visibility::BinaryEntrypoint,
            explicit_inputs: ExplicitInputs::None,
        }
    }

    /// The function's identity and source.
    #[inline]
    #[must_use]
    pub const fn id(&self) -> &FunctionId {
        &self.id
    }

    /// The canonical structured identity.
    #[inline]
    #[must_use]
    pub const fn key(&self) -> &FunctionKey {
        &self.id.key
    }

    /// Whether the function is a public contract or a private detail.
    #[inline]
    #[must_use]
    pub const fn visibility(&self) -> Visibility {
        self.visibility
    }

    /// Whether the signature accepts an explicit runtime input.
    #[inline]
    #[must_use]
    pub const fn explicit_inputs(&self) -> ExplicitInputs {
        self.explicit_inputs
    }
}

/// The deduplicated, canonically ordered verification targets of one
/// invocation (IDEA Section 5.1).
///
/// The keyed carrier verifies a function touched by several hunks
/// exactly once, and fixes the canonical target order that task
/// planning walks. Two targets sharing a key but occupying different
/// source are a contradiction rather than a duplicate, so they refuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSet(BTreeMap<FunctionKey, TargetFunction>);

impl TargetSet {
    /// Builds a target set from an already-keyed carrier.
    ///
    /// Crate-internal discovery uses this after its collection map has
    /// already established one target per structured identity.
    #[inline]
    #[must_use]
    pub(crate) const fn from_keyed(targets: BTreeMap<FunctionKey, TargetFunction>) -> Self {
        Self(targets)
    }

    /// Builds one deduplicated target set.
    ///
    /// # Errors
    ///
    /// Returns an error when two targets share a structured identity
    /// but disagree about the file, span, or visibility they carry.
    #[inline]
    pub fn new(targets: Vec<TargetFunction>) -> Result<Self, Error> {
        let mut keyed: BTreeMap<FunctionKey, TargetFunction> = BTreeMap::new();
        for target in targets {
            let key = target.key().clone();
            match keyed.get(&key) {
                Some(existing) if *existing != target => {
                    return Err(Error::IdentityConflict {
                        function: key.qualified(),
                    });
                }
                Some(_) | None => {
                    keyed.insert(key, target);
                }
            }
        }
        Ok(Self(keyed))
    }

    /// Every target in canonical identity order.
    #[inline]
    pub fn targets(&self) -> impl Iterator<Item = &TargetFunction> {
        self.0.values()
    }

    /// Whether this set contains one canonical structured identity.
    #[inline]
    #[must_use]
    pub(crate) fn contains(&self, key: &FunctionKey) -> bool {
        self.0.contains_key(key)
    }

    /// The number of distinct targets.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether no function is targeted, which IDEA Section 5.4
    /// reports as an empty selection.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Function-identity tests grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use crate::model::function::{
        CargoTarget, CfgActivity, FunctionId, FunctionKey, Identifier, ModulePath, Owner,
        PackageName, PredicateEvidence, SourceRange, TargetKind, TargetName, TraitPath, TypePath,
    };
    use crate::model::repository::RepositoryPath;
    use core::fmt;

    /// Parses an identifier the fixtures require to be valid.
    fn identifier(text: &str) -> Identifier {
        Identifier::parse(text).expect("the fixture identifier must parse")
    }

    /// Parses a module path the fixtures require to be valid.
    fn module_path(text: &str) -> ModulePath {
        ModulePath::parse(text).expect("the fixture module path must parse")
    }

    /// Parses a type path the fixtures require to be valid.
    fn type_path(text: &str) -> TypePath {
        TypePath::parse(text).expect("the fixture type path must parse")
    }

    /// Parses a trait path the fixtures require to be valid.
    fn trait_path(text: &str) -> TraitPath {
        TraitPath::parse(text).expect("the fixture trait path must parse")
    }

    /// The fixture Cargo target.
    fn cargo_target() -> CargoTarget {
        CargoTarget {
            package: PackageName::parse("rust-test-isolator")
                .expect("the fixture package must parse"),
            name: TargetName::parse("rust-test-isolator").expect("the fixture target must parse"),
            kind: TargetKind::Library,
        }
    }

    /// A function key in the given module with the given owner.
    pub(super) fn entrypoint_fixture_key(shape: (bool, bool, bool, bool)) -> FunctionKey {
        let (binary, root, free, main) = shape;
        let mut value = key(
            if root { "" } else { "nested" },
            if free {
                Owner::Free
            } else {
                Owner::Inherent {
                    type_path: type_path("ObjectId"),
                }
            },
            if main { "main" } else { "helper" },
        );
        value.target.kind = if binary {
            TargetKind::Binary
        } else {
            TargetKind::Library
        };
        value
    }

    mod function_key {
        mod has_entrypoint_shape {
            use super::super::entrypoint_fixture_key;

            #[test]
            fn recognizes_a_root_free_binary_main() {
                let key = entrypoint_fixture_key((true, true, true, true));

                let result = key.has_entrypoint_shape();

                assert!(result);
            }

            #[test]
            fn rejects_a_library_main() {
                let key = entrypoint_fixture_key((false, true, true, true));

                let result = key.has_entrypoint_shape();

                assert!(!result);
            }
        }
    }

    mod target_function {
        mod binary_entrypoint {
            use crate::discover::current::test_binary_entrypoint;
            use crate::model::function::{ExplicitInputs, Visibility};

            #[test]
            fn retains_the_parser_confirmed_identity_and_shape() {
                let target = test_binary_entrypoint("alpha", "alpha");

                assert_eq!(target.key().qualified(), "main");
                assert_eq!(target.visibility(), Visibility::BinaryEntrypoint);
                assert_eq!(target.explicit_inputs(), ExplicitInputs::None);
            }
        }

        mod new {
            use super::super::{entrypoint_fixture_key, identity};
            use crate::model::function::{
                CfgActivity, Error, ExplicitInputs, TargetFunction, Visibility,
            };

            #[test]
            fn refuses_publicly_forged_binary_entrypoint_admission() {
                let key = entrypoint_fixture_key((true, true, true, true));
                let qualified = key.qualified();

                let error = TargetFunction::new(
                    identity(key),
                    Visibility::BinaryEntrypoint,
                    ExplicitInputs::None,
                    &CfgActivity::Active,
                )
                .expect_err("public construction must not admit a binary entrypoint");

                assert_eq!(
                    error,
                    Error::InvalidEntrypoint {
                        function: qualified
                    }
                );
            }
        }
    }

    fn key(module: &str, owner: Owner, name: &str) -> FunctionKey {
        FunctionKey {
            target: cargo_target(),
            module_path: module_path(module),
            owner,
            name: identifier(name),
        }
    }

    /// A function identity for the given key.
    pub(super) fn identity(key: FunctionKey) -> FunctionId {
        FunctionId {
            key,
            file: RepositoryPath::parse("src/lib.rs").expect("the fixture path must parse"),
            span: SourceRange::new(0, 32).expect("the fixture span must build"),
        }
    }

    /// An inactive configuration outcome.
    fn inactive() -> CfgActivity {
        CfgActivity::Inactive {
            predicate: PredicateEvidence::new("feature = \"extra\"")
                .expect("the fixture predicate must record"),
        }
    }

    /// A sink that accepts a fixed number of writes and refuses every
    /// later one, so a rendering failure lands at a chosen write and
    /// the propagation of that failure becomes observable.
    struct RefusingWriter {
        /// The number of writes still accepted.
        accepted: usize,
    }

    #[expect(
        clippy::missing_trait_methods,
        reason = "the provided defaults for the remaining methods route through write_str"
    )]
    impl fmt::Write for RefusingWriter {
        fn write_str(&mut self, _text: &str) -> fmt::Result {
            match self.accepted.checked_sub(1) {
                Some(remaining) => {
                    self.accepted = remaining;
                    Ok(())
                }
                None => Err(fmt::Error),
            }
        }
    }

    /// The `Error` rendering contract.
    mod error {
        mod fmt {
            mod display {
                mod fmt {

                    use crate::model::function::Error;
                    use crate::model::function::tests::inactive;

                    #[test]
                    fn renders_an_empty_value() {
                        assert_eq!(
                            Error::Empty {
                                domain: "identifier",
                            }
                            .to_string(),
                            "identifier must not be empty"
                        );
                    }

                    #[test]
                    fn renders_a_value_above_its_bound() {
                        assert_eq!(
                            Error::TooLong {
                                domain: "type path depth",
                                limit: 32,
                                length: 33,
                            }
                            .to_string(),
                            "type path depth is 33, above the limit of 32"
                        );
                    }

                    #[test]
                    fn renders_a_value_outside_its_grammar() {
                        assert_eq!(
                            Error::Malformed {
                                domain: "identifier",
                                detail: "an identifier does not start with a digit".to_owned(),
                            }
                            .to_string(),
                            "identifier is malformed: an identifier does not start with a digit"
                        );
                    }

                    #[test]
                    fn renders_a_span_past_the_source_carrier() {
                        assert_eq!(
                            Error::SpanOverflow {
                                start: u32::MAX,
                                length: 2,
                            }
                            .to_string(),
                            "a span starting at 4294967295 with length 2 ends past the source carrier"
                        );
                    }

                    #[test]
                    fn renders_an_invalid_binary_entrypoint() {
                        assert_eq!(
                            Error::InvalidEntrypoint {
                                function: "nested::main".to_owned()
                            }
                            .to_string(),
                            "nested::main is not a root binary entrypoint"
                        );
                    }

                    #[test]
                    fn renders_a_function_that_is_not_compiled() {
                        assert_eq!(
                            Error::NotActive {
                                function: "crate::probe".to_owned(),
                                activity: inactive(),
                            }
                            .to_string(),
                            "crate::probe is inactive under the effective build configuration"
                        );
                    }

                    #[test]
                    fn renders_two_targets_that_share_one_identity() {
                        assert_eq!(
                            Error::IdentityConflict {
                                function: "crate::probe".to_owned(),
                            }
                            .to_string(),
                            "two targets named crate::probe occupy different source"
                        );
                    }
                }
            }
        }
    }

    /// The `Identifier::parse` contract.
    mod identifier_parse {
        use crate::model::function::{Error, Identifier, MAX_IDENTIFIER_BYTES};

        #[test]
        fn accepts_an_ordinary_identifier() {
            let parsed = Identifier::parse("try_new").expect("an ordinary identifier parses");
            assert_eq!(parsed.text(), "try_new");
        }

        #[test]
        fn accepts_a_leading_underscore() {
            let parsed = Identifier::parse("_private").expect("a leading underscore parses");
            assert_eq!(parsed.text(), "_private");
        }

        #[test]
        fn accepts_the_longest_identifier() {
            let longest = "a".repeat(MAX_IDENTIFIER_BYTES);
            let parsed = Identifier::parse(&longest).expect("the bound parses");
            assert_eq!(parsed.text(), longest);
        }

        #[test]
        fn rejects_one_byte_past_the_longest_identifier() {
            let length = MAX_IDENTIFIER_BYTES.wrapping_add(1);
            assert_eq!(
                Identifier::parse(&"a".repeat(length)),
                Err(Error::TooLong {
                    domain: "identifier length",
                    limit: MAX_IDENTIFIER_BYTES,
                    length,
                })
            );
        }

        #[test]
        fn rejects_an_empty_identifier() {
            assert_eq!(
                Identifier::parse(""),
                Err(Error::Empty {
                    domain: "identifier"
                })
            );
        }

        #[test]
        fn rejects_a_leading_digit() {
            assert_eq!(
                Identifier::parse("1st"),
                Err(Error::Malformed {
                    domain: "identifier",
                    detail: "an identifier does not start with a digit".to_owned(),
                })
            );
        }

        #[test]
        fn rejects_a_path_separator() {
            assert_eq!(
                Identifier::parse("a::b"),
                Err(Error::Malformed {
                    domain: "identifier",
                    detail: "character ':' is not allowed in an identifier".to_owned(),
                })
            );
        }

        #[test]
        fn rejects_a_raw_identifier_prefix() {
            assert_eq!(
                Identifier::parse("r#match"),
                Err(Error::Malformed {
                    domain: "identifier",
                    detail: "character '#' is not allowed in an identifier".to_owned(),
                })
            );
        }

        #[test]
        fn rejects_a_non_ascii_identifier() {
            assert_eq!(
                Identifier::parse("caf\u{e9}"),
                Err(Error::Malformed {
                    domain: "identifier",
                    detail: "character '\u{e9}' is not allowed in an identifier".to_owned(),
                })
            );
        }
    }

    /// The `ModulePath::parse` contract.
    mod module_path_parse {
        use crate::model::function::{Error, MAX_PATH_COMPONENTS, ModulePath};

        #[test]
        fn parses_the_empty_text_as_the_root_module() {
            let parsed = ModulePath::parse("").expect("the root module parses");
            assert!(parsed.is_root());
        }

        #[test]
        fn parses_a_nested_module_and_renders_it_back() {
            let parsed = ModulePath::parse("model::function").expect("a nested module parses");
            assert_eq!(parsed.to_string(), "model::function");
        }

        #[test]
        fn renders_the_root_module_as_empty_text() {
            let parsed = ModulePath::parse("").expect("the root module parses");
            assert_eq!(parsed.to_string(), "");
        }

        #[test]
        fn accepts_the_deepest_module_path() {
            let deepest = vec!["a"; MAX_PATH_COMPONENTS].join("::");
            let parsed = ModulePath::parse(&deepest).expect("the bound parses");
            assert_eq!(parsed.components().len(), MAX_PATH_COMPONENTS);
        }

        #[test]
        fn rejects_one_component_past_the_deepest_module_path() {
            let length = MAX_PATH_COMPONENTS.wrapping_add(1);
            assert_eq!(
                ModulePath::parse(&vec!["a"; length].join("::")),
                Err(Error::TooLong {
                    domain: "module path depth",
                    limit: MAX_PATH_COMPONENTS,
                    length,
                })
            );
        }

        #[test]
        fn rejects_a_component_outside_the_identifier_grammar() {
            assert_eq!(
                ModulePath::parse("model::1function"),
                Err(Error::Malformed {
                    domain: "identifier",
                    detail: "an identifier does not start with a digit".to_owned(),
                })
            );
        }
    }

    /// The `TypePath` contracts.
    mod type_path {
        /// The `TypePath::parse` contract.
        mod parse {
            use crate::model::function::{Error, MAX_PATH_COMPONENTS, TypePath};

            #[test]
            fn parses_a_single_segment_and_renders_it_back() {
                let parsed = TypePath::parse("ObjectId").expect("a single segment parses");
                assert_eq!(parsed.to_string(), "ObjectId");
            }

            #[test]
            fn parses_a_qualified_type_and_renders_it_back() {
                let parsed = TypePath::parse("model::ObjectId").expect("a qualified type parses");
                assert_eq!(parsed.to_string(), "model::ObjectId");
            }

            #[test]
            fn rejects_an_empty_path() {
                assert_eq!(
                    TypePath::parse(""),
                    Err(Error::Empty {
                        domain: "identifier"
                    })
                );
            }

            #[test]
            fn rejects_a_segment_outside_the_identifier_grammar() {
                assert_eq!(
                    TypePath::parse("model::0bject"),
                    Err(Error::Malformed {
                        domain: "identifier",
                        detail: "an identifier does not start with a digit".to_owned(),
                    })
                );
            }

            #[test]
            fn accepts_the_deepest_path() {
                let deepest = vec!["a"; MAX_PATH_COMPONENTS].join("::");
                let parsed = TypePath::parse(&deepest).expect("the deepest path must parse");
                assert_eq!(parsed.to_string(), deepest);
            }

            #[test]
            fn rejects_one_segment_past_the_deepest_path() {
                let length = MAX_PATH_COMPONENTS.wrapping_add(1);
                assert_eq!(
                    TypePath::parse(&vec!["a"; length].join("::")),
                    Err(Error::TooLong {
                        domain: "type path depth",
                        limit: MAX_PATH_COMPONENTS,
                        length,
                    })
                );
            }
        }

        /// The `TypePath::segments` contract.
        mod segments {
            use super::super::{identifier, type_path};
            use crate::model::function::Identifier;

            #[test]
            fn reports_every_segment_starting_with_the_head() {
                assert_eq!(
                    type_path("model::repository::ObjectId")
                        .segments()
                        .collect::<Vec<&Identifier>>(),
                    vec![
                        &identifier("model"),
                        &identifier("repository"),
                        &identifier("ObjectId"),
                    ]
                );
            }
        }

        /// The `fmt::Display for TypePath::fmt` contract.
        mod fmt {
            /// The `fmt::Display` owner.
            mod display {
                /// The `fmt` function contract.
                mod fmt {
                    use super::super::super::super::{RefusingWriter, type_path};
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn refuses_to_render_past_a_refused_head_write() {
                        let path = type_path("model::ObjectId");
                        let mut sink = RefusingWriter { accepted: 0 };
                        assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
                    }

                    #[test]
                    fn refuses_to_render_past_a_refused_tail_write() {
                        let path = type_path("model::ObjectId");
                        let mut sink = RefusingWriter { accepted: 1 };
                        assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
                    }
                }
            }
        }
    }

    /// The `TraitPath` contracts.
    mod trait_path {
        /// The `TraitPath::parse` contract.
        mod parse {
            use crate::model::function::{Error, MAX_TRAIT_ARGUMENTS, TraitPath};

            #[test]
            fn accepts_a_trait_without_arguments() {
                let path =
                    TraitPath::parse("fmt::Display").expect("a non-generic trait path must parse");

                assert_eq!(path.to_string(), "fmt::Display");
            }

            #[test]
            fn retains_one_qualified_type_argument() {
                let path = TraitPath::parse("From<process::Error>")
                    .expect("a generic trait path must parse");

                assert_eq!(path.to_string(), "From<process::Error>");
            }

            #[test]
            fn retains_multiple_type_arguments_in_order() {
                let path = TraitPath::parse("Convert<source::Error,target::Error>")
                    .expect("multiple trait arguments must parse");

                assert_eq!(path.to_string(), "Convert<source::Error,target::Error>");
            }

            #[test]
            fn rejects_an_empty_argument_list() {
                assert_eq!(
                    TraitPath::parse("From<>"),
                    Err(Error::Empty {
                        domain: "trait generic arguments"
                    })
                );
            }

            #[test]
            fn rejects_a_missing_closing_delimiter() {
                assert_eq!(
                    TraitPath::parse("From<process::Error"),
                    Err(Error::Malformed {
                        domain: "trait path",
                        detail: "generic arguments end with `>`".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_every_unbalanced_recursive_delimiter_direction() {
                for text in ["From<Outer<Error>>>>", "From<Outer<Error>"] {
                    assert!(matches!(
                        TraitPath::parse(text),
                        Err(Error::Malformed {
                            domain: "trait path",
                            ..
                        })
                    ));
                }
            }

            #[test]
            fn rejects_empty_leading_and_trailing_arguments() {
                for text in ["Convert<,Error>", "Convert<Error,>", "From<Outer<A,,B>>"] {
                    assert_eq!(
                        TraitPath::parse(text),
                        Err(Error::Empty {
                            domain: "trait generic arguments"
                        })
                    );
                }
            }

            #[test]
            fn retains_nested_generic_arguments() {
                let cases = [
                    "TryFrom<Dag<NestedWorkflow<T>>>",
                    "TryFrom<RawWorkflow<T>>",
                    "Convert<Result<A,B>,Option<C>>",
                ];

                let rendered = cases.map(|text| {
                    TraitPath::parse(text)
                        .expect("a supported nested trait path must parse")
                        .to_string()
                });

                assert_eq!(rendered, cases);
            }

            #[test]
            fn counts_the_complete_recursive_argument_forest() {
                let mut ceiling = "Leaf".to_owned();
                for index in 1..MAX_TRAIT_ARGUMENTS {
                    ceiling = format!("Node{index}<{ceiling}>");
                }
                let accepted = format!("Convert<{ceiling}>");
                let excessive = format!("Convert<Outer<{ceiling}>>");

                let rendered = TraitPath::parse(&accepted)
                    .expect("the complete recursive node ceiling must parse")
                    .to_string();
                let refusal = TraitPath::parse(&excessive);

                assert_eq!(rendered, accepted);
                assert_eq!(
                    refusal,
                    Err(Error::TooLong {
                        domain: "trait generic argument count",
                        limit: MAX_TRAIT_ARGUMENTS,
                        length: MAX_TRAIT_ARGUMENTS.wrapping_add(1),
                    })
                );
            }

            #[test]
            fn retains_reference_and_lifetime_structure() {
                for text in [
                    "From<&str>",
                    "From<&mut Input>",
                    "From<&'a Input>",
                    "From<&'static mut Input>",
                    "From<&'_ Input>",
                    "From<&&mut Input>",
                    "Convert<'a,Wrapper<&'b Input>,&mut &'static Input,'_>",
                ] {
                    let path = TraitPath::parse(text).expect("supported argument must parse");
                    assert_eq!(path.to_string(), text);
                    assert_eq!(TraitPath::parse(&path.to_string()), Ok(path));
                }
                let elided = TraitPath::parse("From<&Input>").expect("elided reference");
                let explicit = TraitPath::parse("From<&'_ Input>").expect("explicit placeholder");
                assert_ne!(elided, explicit);
                assert_ne!(
                    TraitPath::parse("From<&'a Input>"),
                    TraitPath::parse("From<&'b Input>")
                );
            }

            #[test]
            fn rejects_malformed_references_and_lifetimes() {
                for text in [
                    "From<&>",
                    "From<&mut >",
                    "From<&mut>",
                    "From<&'a mut>",
                    "From<&'a>",
                    "From<&' Input>",
                    "From<&'1a Input>",
                    "From<&'mut Input>",
                    "From<'mut>",
                    "From<'self>",
                    "From<'a::b>",
                    "From<'r#name>",
                    "From<&'a  Input>",
                    "From<& 'a Input>",
                    "From<&'a mut >",
                    "From<&'a 'b>",
                    "From<&(Input,Input)>",
                    "From<Wrapper<&(Input,Input)>>",
                    "From<&[u8]>",
                ] {
                    assert!(TraitPath::parse(text).is_err(), "{text} must refuse");
                }
            }

            #[test]
            fn budgets_reference_and_explicit_lifetime_nodes() {
                for accepted in [
                    format!("From<{}Input>", "&".repeat(15)),
                    format!("From<{}&'a Input>", "&".repeat(13)),
                    format!("Convert<{}>", vec!["'a"; 16].join(",")),
                ] {
                    assert!(TraitPath::parse(&accepted).is_ok(), "{accepted}");
                }
                for excessive in [
                    format!("From<{}Input>", "&".repeat(16)),
                    format!("From<{}&'a Input>", "&".repeat(14)),
                    format!("From<{}&'a Input>", "&".repeat(15)),
                    format!("Convert<{}>", vec!["'a"; 17].join(",")),
                ] {
                    assert_eq!(
                        TraitPath::parse(&excessive),
                        Err(Error::TooLong {
                            domain: "trait generic argument count",
                            limit: MAX_TRAIT_ARGUMENTS,
                            length: 17,
                        })
                    );
                }
            }

            #[test]
            fn retains_a_lifetime_argument() {
                assert_eq!(
                    TraitPath::parse("Borrow<'a>")
                        .expect("a lifetime must parse")
                        .to_string(),
                    "Borrow<'a>"
                );
            }

            #[test]
            fn rejects_a_const_argument() {
                TraitPath::parse("Array<3>")
                    .expect_err("a const is outside the nominal argument grammar");
            }

            #[test]
            fn rejects_an_associated_constraint() {
                TraitPath::parse("Iterator<Item=u8>")
                    .expect_err("an associated constraint is outside the nominal argument grammar");
            }

            #[test]
            fn rejects_parenthesized_arguments() {
                TraitPath::parse("Fn()")
                    .expect_err("parenthesized arguments are outside the nominal path grammar");
            }

            #[test]
            fn rejects_a_qualified_self_argument() {
                TraitPath::parse("From<<T as Trait>::Associated>")
                    .expect_err("qualified self is outside the nominal argument grammar");
            }

            #[test]
            fn retains_a_reference_argument() {
                assert_eq!(
                    TraitPath::parse("From<&u8>")
                        .expect("a reference must parse")
                        .to_string(),
                    "From<&u8>"
                );
            }

            #[test]
            fn rejects_a_tuple_argument() {
                TraitPath::parse("From<(u8,u8)>")
                    .expect_err("a tuple is outside the nominal argument grammar");
            }

            #[test]
            fn rejects_generics_on_a_non_final_path_segment() {
                TraitPath::parse("From<Outer<T>::Inner>")
                    .expect_err("only the final nominal path segment may carry arguments");
            }

            #[test]
            fn rejects_an_invalid_non_generic_trait_path() {
                assert!(matches!(
                    TraitPath::parse("0Trait"),
                    Err(Error::Malformed {
                        domain: "identifier",
                        ..
                    })
                ));
            }

            #[test]
            fn rejects_an_invalid_generic_trait_base() {
                assert!(matches!(
                    TraitPath::parse("0Trait<Error>"),
                    Err(Error::Malformed {
                        domain: "identifier",
                        ..
                    })
                ));
            }

            #[test]
            fn accepts_the_argument_count_ceiling() {
                let arguments = vec!["Error"; MAX_TRAIT_ARGUMENTS].join(",");
                let text = format!("Convert<{arguments}>");

                let path =
                    TraitPath::parse(&text).expect("the trait argument count ceiling must parse");

                assert_eq!(path.to_string(), text);
            }

            #[test]
            fn rejects_the_first_argument_above_the_ceiling() {
                let length = MAX_TRAIT_ARGUMENTS.wrapping_add(1);
                let arguments = vec!["Error"; length].join(",");

                assert_eq!(
                    TraitPath::parse(&format!("Convert<{arguments}>")),
                    Err(Error::TooLong {
                        domain: "trait generic argument count",
                        limit: MAX_TRAIT_ARGUMENTS,
                        length,
                    })
                );
            }
        }

        /// The `TraitPath::has_extended_arguments` contract.
        mod has_extended_arguments {
            use crate::model::function::TraitPath;

            #[test]
            fn detects_extended_nodes_at_every_depth() {
                for (text, expected) in [
                    ("Convert", false),
                    ("Convert<Outer<Inner>>", false),
                    ("Convert<&Input>", true),
                    ("Convert<'a>", true),
                    ("Convert<Outer<Inner<'a>>>", true),
                    ("Convert<Outer<&Input>>", true),
                ] {
                    let path = TraitPath::parse(text).expect("supported trait path");
                    assert_eq!(path.has_extended_arguments(), expected, "{text}");
                }
            }
        }

        /// The `TraitPath::without_arguments` contract.
        mod without_arguments {
            use crate::model::function::TraitPath;

            #[test]
            fn removes_every_argument_without_changing_the_base_path() {
                let path = TraitPath::parse("Convert<source::Error,target::Error>")
                    .expect("the generic trait path must parse");

                let projected = path.without_arguments();

                assert_eq!(projected.to_string(), "Convert");
            }
        }

        /// The `TraitPath::base_segments` contract.
        mod base_segments {
            use crate::model::function::TraitPath;

            #[test]
            fn reports_only_the_trait_path_before_its_arguments() {
                let path = TraitPath::parse("conversion::Convert<source::Error,target::Error>")
                    .expect("the generic trait path must parse");

                let observed = path
                    .base_segments()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();

                assert_eq!(observed, ["conversion", "Convert"]);
            }
        }

        /// The `TraitPath::argument_carrier_segments` contract.
        mod argument_carrier_segments {
            use crate::model::function::TraitPath;

            #[test]
            fn prefixes_leading_references_and_omits_lifetimes() {
                for (text, expected) in [
                    ("Convert<&Input>", vec!["shared_ref", "Input"]),
                    ("Convert<&mut Input>", vec!["mut_ref", "Input"]),
                    (
                        "Convert<'a,&'b mut &Input,Wrapper<&Input>>",
                        vec!["mut_ref", "shared_ref", "Input", "Wrapper"],
                    ),
                    ("Convert<'a,'static,'_>", vec![]),
                ] {
                    let path = TraitPath::parse(text).expect("supported trait path");
                    let observed = path
                        .argument_carrier_segments()
                        .map(|part| part.to_string())
                        .collect::<Vec<_>>();
                    assert_eq!(observed, expected);
                }
            }

            #[test]
            fn reports_each_top_level_carrier_path_without_nested_arguments() {
                let path = TraitPath::parse("TryFrom<Dag<NestedWorkflow<T>>,raw::RawWorkflow<T>>")
                    .expect("the nested generic trait path must parse");

                let observed = path
                    .argument_carrier_segments()
                    .map(|component| component.to_string())
                    .collect::<Vec<_>>();

                assert_eq!(observed, ["Dag", "raw", "RawWorkflow"]);
            }
        }

        /// The `TraitPath::segments` contract.
        mod segments {
            use crate::model::function::TraitPath;

            #[test]
            fn retains_lifetime_identifiers_in_recursive_order() {
                let path = TraitPath::parse("Convert<'a,&'b mut Outer<&Input,'static>,&Other>")
                    .expect("supported trait path");
                let observed = path.segments().map(ToString::to_string).collect::<Vec<_>>();
                assert_eq!(
                    observed,
                    ["Convert", "a", "b", "Outer", "Input", "static", "Other"]
                );
            }

            #[test]
            fn retains_base_and_recursive_argument_segments_in_identity_order() {
                let path =
                    TraitPath::parse("convert::TryFrom<Dag<NestedWorkflow<T>>,target::Error>")
                        .expect("the generic trait path must parse");

                let segments = path.segments().map(ToString::to_string).collect::<Vec<_>>();

                assert_eq!(
                    segments,
                    [
                        "convert",
                        "TryFrom",
                        "Dag",
                        "NestedWorkflow",
                        "T",
                        "target",
                        "Error",
                    ]
                );
            }
        }

        /// The `fmt::Display for TraitPath::fmt` contract.
        mod fmt {
            /// The `fmt::Display` owner.
            mod display {
                /// The `fmt` function contract.
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::function::TraitPath;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_a_trait_without_arguments() {
                        let path = TraitPath::parse("fmt::Display")
                            .expect("the non-generic trait path must parse");

                        assert_eq!(path.to_string(), "fmt::Display");
                    }

                    #[test]
                    fn renders_nested_arguments_in_exact_source_order() {
                        let text = "Convert<Result<A,B>,Option<C>>";
                        let path = TraitPath::parse(text)
                            .expect("the recursive nominal trait path must parse");

                        assert_eq!(path.to_string(), text);
                    }

                    #[test]
                    fn propagates_every_recursive_write_boundary() {
                        let text = "TryFrom<Dag<NestedWorkflow<T>>>";
                        let path =
                            TraitPath::parse(text).expect("the recursive trait path must parse");

                        for accepted in 0..10 {
                            let mut sink = RefusingWriter { accepted };

                            assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
                        }
                        assert_eq!(path.to_string(), text);
                    }

                    #[test]
                    fn propagates_every_reference_rendering_failure() {
                        let text = "Convert<'a,&'static mut &Input>";
                        let path = TraitPath::parse(text).expect("supported trait path");
                        for accepted in 0..13 {
                            let mut sink = RefusingWriter { accepted };
                            assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
                        }
                        let mut sink = RefusingWriter { accepted: 13 };
                        assert_eq!(write!(sink, "{path}"), Ok(()));
                        assert_eq!(path.to_string(), text);
                    }

                    #[test]
                    fn refuses_the_base_path_write() {
                        let path = TraitPath::parse("From<Error>")
                            .expect("the generic trait path must parse");
                        let mut sink = RefusingWriter { accepted: 0 };

                        let result = write!(sink, "{path}");

                        assert_eq!(result, Err(fmt::Error));
                    }

                    #[test]
                    fn refuses_after_the_base_path() {
                        let path = TraitPath::parse("From<process::Error>")
                            .expect("the generic trait path must parse");
                        let mut sink = RefusingWriter { accepted: 1 };

                        let result = write!(sink, "{path}");

                        assert_eq!(result, Err(fmt::Error));
                    }

                    #[test]
                    fn refuses_between_generic_arguments() {
                        let path = TraitPath::parse("Convert<Source,Target>")
                            .expect("the generic trait path must parse");
                        let mut sink = RefusingWriter { accepted: 3 };

                        let result = write!(sink, "{path}");

                        assert_eq!(result, Err(fmt::Error));
                    }

                    #[test]
                    fn refuses_inside_the_second_generic_argument() {
                        let path = TraitPath::parse("Convert<Source,Target>")
                            .expect("the generic trait path must parse");
                        let mut sink = RefusingWriter { accepted: 4 };

                        let result = write!(sink, "{path}");

                        assert_eq!(result, Err(fmt::Error));
                    }

                    #[test]
                    fn refuses_the_closing_delimiter() {
                        let path = TraitPath::parse("From<Error>")
                            .expect("the generic trait path must parse");
                        let mut sink = RefusingWriter { accepted: 3 };

                        let result = write!(sink, "{path}");

                        assert_eq!(result, Err(fmt::Error));
                    }
                }
            }
        }
    }

    /// The `ModulePath` rendering contract.
    mod module_path_display {
        use super::{RefusingWriter, module_path};
        use core::fmt::{self, Write as _};

        #[test]
        fn renders_the_root_module_as_the_empty_path() {
            assert_eq!(module_path("").to_string(), "");
        }

        #[test]
        fn refuses_to_render_past_a_refused_head_write() {
            let path = module_path("model::function");
            let mut sink = RefusingWriter { accepted: 0 };
            assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
        }

        #[test]
        fn refuses_to_render_past_a_refused_tail_write() {
            let path = module_path("model::function");
            let mut sink = RefusingWriter { accepted: 1 };
            assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
        }
    }

    /// The `FunctionKind::name` contract.
    mod function_kind_name {
        use crate::model::function::FunctionKind;

        #[test]
        fn names_every_function_kind() {
            assert_eq!(
                [
                    FunctionKind::FreeFunction,
                    FunctionKind::InherentMethod,
                    FunctionKind::TraitMethod,
                ]
                .map(FunctionKind::name),
                ["free-function", "inherent-method", "trait-method"]
            );
        }
    }

    /// The `Visibility::name` contract.
    mod visibility {
        mod name {

            use crate::model::function::Visibility;

            #[test]
            fn names_every_visibility() {
                assert_eq!(
                    [
                        Visibility::BinaryEntrypoint,
                        Visibility::PublicContract,
                        Visibility::PrivateImplementation
                    ]
                    .map(Visibility::name),
                    ["binary-entrypoint", "public", "private"]
                );
            }
        }
    }

    /// The `PredicateEvidence::new` contract.
    mod predicate_evidence_new {
        use crate::model::function::{Error, MAX_PREDICATE_BYTES, PredicateEvidence};

        #[test]
        fn records_a_rendered_predicate() {
            let evidence =
                PredicateEvidence::new("feature = \"extra\"").expect("a predicate must record");
            assert_eq!(evidence.text(), "feature = \"extra\"");
        }

        #[test]
        fn renders_back_to_the_recorded_text() {
            let evidence =
                PredicateEvidence::new("feature = \"extra\"").expect("a predicate must record");
            assert_eq!(evidence.to_string(), "feature = \"extra\"");
        }

        #[test]
        fn records_the_longest_predicate() {
            let longest = "a".repeat(MAX_PREDICATE_BYTES);
            let evidence = PredicateEvidence::new(&longest).expect("the longest must record");
            assert_eq!(evidence.text(), longest);
        }

        #[test]
        fn rejects_one_byte_past_the_longest_predicate() {
            let length = MAX_PREDICATE_BYTES.wrapping_add(1);
            assert_eq!(
                PredicateEvidence::new(&"a".repeat(length)),
                Err(Error::TooLong {
                    domain: "predicate evidence length",
                    limit: MAX_PREDICATE_BYTES,
                    length,
                })
            );
        }

        #[test]
        fn rejects_an_empty_predicate() {
            assert_eq!(
                PredicateEvidence::new(""),
                Err(Error::Empty {
                    domain: "predicate evidence"
                })
            );
        }
    }

    /// The `CfgActivity::describe` contract.
    mod cfg_activity_describe {
        use super::inactive;
        use crate::model::function::{CfgActivity, PredicateEvidence};

        #[test]
        fn describes_every_configuration_outcome() {
            let unsupported = CfgActivity::Unsupported {
                predicate: PredicateEvidence::new("unknown_atom")
                    .expect("the fixture predicate must record"),
            };
            assert_eq!(
                [
                    CfgActivity::Active.describe(),
                    inactive().describe(),
                    unsupported.describe(),
                ],
                ["active", "inactive", "of undecidable activity"]
            );
        }
    }

    /// The `TargetName::parse` contract.
    mod target_name_parse {
        use crate::model::function::TargetName;

        #[test]
        fn reports_the_parsed_name() {
            let name = TargetName::parse("rust-test-isolator").expect("the fixture must parse");
            assert_eq!(name.text(), "rust-test-isolator");
        }
    }

    /// The `TargetKind::name` contract.
    mod target_kind_name {
        use crate::model::function::TargetKind;

        #[test]
        fn names_every_target_kind() {
            assert_eq!(
                [TargetKind::Library, TargetKind::Binary].map(TargetKind::name),
                ["lib", "bin"]
            );
        }
    }

    /// The `CargoTarget` rendering contract.
    mod cargo_target_display {
        use super::cargo_target;

        #[test]
        fn renders_the_package_kind_and_name() {
            assert_eq!(
                cargo_target().to_string(),
                "rust-test-isolator:lib:rust-test-isolator"
            );
        }
    }

    /// The `SourceRange::length` and `SourceRange` rendering contracts.
    mod source_range_length {
        use crate::model::function::SourceRange;
        use core::num::NonZeroU32;

        #[test]
        fn reports_the_recorded_length() {
            let range = SourceRange::new(4, 32).expect("the fixture span must build");
            assert_eq!(
                range.length(),
                NonZeroU32::new(32).expect("thirty-two is positive")
            );
        }

        #[test]
        fn renders_the_half_open_range() {
            let range = SourceRange::new(4, 32).expect("the fixture span must build");
            assert_eq!(range.to_string(), "4..36");
        }
    }

    /// The `Owner::kind` contract.
    mod owner_kind {
        use super::{trait_path, type_path};
        use crate::model::function::{FunctionKind, Owner};

        #[test]
        fn a_free_owner_is_a_free_function() {
            assert_eq!(Owner::Free.kind(), FunctionKind::FreeFunction);
        }

        #[test]
        fn an_inherent_owner_is_an_inherent_method() {
            let owner = Owner::Inherent {
                type_path: type_path("ObjectId"),
            };
            assert_eq!(owner.kind(), FunctionKind::InherentMethod);
        }

        #[test]
        fn a_trait_owner_is_a_trait_method() {
            let owner = Owner::Trait {
                trait_path: trait_path("Display"),
                type_path: type_path("ObjectId"),
            };
            assert_eq!(owner.kind(), FunctionKind::TraitMethod);
        }
    }

    /// The `SourceRange::new` contract.
    mod source_range_new {
        use crate::model::function::{Error, SourceRange};

        #[test]
        fn accepts_a_one_byte_span() {
            let span = SourceRange::new(7, 1).expect("a one-byte span builds");
            assert_eq!(span.start(), 7);
            assert_eq!(span.end(), 8);
        }

        #[test]
        fn accepts_a_span_ending_exactly_at_the_carrier_limit() {
            let span = SourceRange::new(u32::MAX.wrapping_sub(1), 1)
                .expect("a span ending at the limit builds");
            assert_eq!(span.end(), u32::MAX);
        }

        #[test]
        fn rejects_a_zero_length_span() {
            assert_eq!(
                SourceRange::new(7, 0),
                Err(Error::SpanOverflow {
                    start: 7,
                    length: 0
                })
            );
        }

        #[test]
        fn rejects_a_span_ending_one_byte_past_the_carrier_limit() {
            assert_eq!(
                SourceRange::new(u32::MAX, 1),
                Err(Error::SpanOverflow {
                    start: u32::MAX,
                    length: 1,
                })
            );
        }
    }

    /// The `SourceRange::intersects` contract.
    mod source_range_intersects {
        use crate::model::function::SourceRange;

        /// Builds a span the fixtures require to be valid.
        fn span(start: u32, length: u32) -> SourceRange {
            SourceRange::new(start, length).expect("the fixture span must build")
        }

        #[test]
        fn overlapping_spans_intersect() {
            assert!(span(0, 10).intersects(span(5, 10)));
        }

        #[test]
        fn a_span_intersects_itself() {
            assert!(span(0, 10).intersects(span(0, 10)));
        }

        #[test]
        fn adjacent_spans_never_intersect() {
            assert!(!span(0, 10).intersects(span(10, 10)));
        }

        #[test]
        fn intersection_is_symmetric() {
            assert_eq!(
                span(0, 10).intersects(span(5, 1)),
                span(5, 1).intersects(span(0, 10))
            );
        }
    }

    /// The `FunctionKey::qualified` contract.
    mod function_key_qualified {
        use super::{key, trait_path, type_path};
        use crate::model::function::{FunctionKind, Owner};

        #[test]
        fn reports_its_kind_from_the_owner() {
            assert_eq!(
                key("model", Owner::Free, "double").kind(),
                FunctionKind::FreeFunction
            );
        }

        #[test]
        fn renders_a_root_free_function_as_its_name() {
            assert_eq!(key("", Owner::Free, "double").qualified(), "double");
        }

        #[test]
        fn renders_a_nested_free_function_with_its_module() {
            assert_eq!(
                key("model::function", Owner::Free, "double").qualified(),
                "model::function::double"
            );
        }

        #[test]
        fn renders_an_inherent_method_with_its_owner() {
            let owner = Owner::Inherent {
                type_path: type_path("ObjectId"),
            };
            assert_eq!(
                key("model", owner, "parse").qualified(),
                "model::ObjectId::parse"
            );
        }

        #[test]
        fn renders_a_trait_method_with_both_paths() {
            let owner = Owner::Trait {
                trait_path: trait_path("Display"),
                type_path: type_path("ObjectId"),
            };
            assert_eq!(
                key("model", owner, "fmt").qualified(),
                "model::<Display for ObjectId>::fmt"
            );
        }

        #[test]
        fn distinguishes_same_named_methods_on_different_owners() {
            let inherent = Owner::Inherent {
                type_path: type_path("ObjectId"),
            };
            let other = Owner::Inherent {
                type_path: type_path("PathSegment"),
            };
            assert_ne!(
                key("model", inherent, "parse").qualified(),
                key("model", other, "parse").qualified()
            );
        }
    }

    /// The `TargetFunction::new` contract.
    mod target_function_new {
        use super::{identity, inactive, key};
        use crate::model::function::{
            CfgActivity, Error, ExplicitInputs, Owner, PredicateEvidence, TargetFunction,
            Visibility,
        };

        #[test]
        fn accepts_an_active_function() {
            let target = TargetFunction::new(
                identity(key("model", Owner::Free, "double")),
                Visibility::PublicContract,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("an active function is a valid target");
            assert_eq!(target.id().key.qualified(), "model::double");
            assert_eq!(target.visibility(), Visibility::PublicContract);
            assert_eq!(target.explicit_inputs(), ExplicitInputs::Present);
        }

        #[test]
        fn retains_a_function_with_no_explicit_inputs() {
            let target = TargetFunction::new(
                identity(key("model", Owner::Free, "version")),
                Visibility::PublicContract,
                ExplicitInputs::None,
                &CfgActivity::Active,
            )
            .expect("an active function is a valid target");

            assert_eq!(target.explicit_inputs(), ExplicitInputs::None);
        }

        #[test]
        fn rejects_an_inactive_function() {
            assert_eq!(
                TargetFunction::new(
                    identity(key("model", Owner::Free, "double")),
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                    &inactive(),
                ),
                Err(Error::NotActive {
                    function: "model::double".to_owned(),
                    activity: inactive(),
                })
            );
        }

        #[test]
        fn rejects_a_function_of_undecidable_activity() {
            let unsupported = CfgActivity::Unsupported {
                predicate: PredicateEvidence::new("custom_flag")
                    .expect("the fixture predicate must record"),
            };
            assert_eq!(
                TargetFunction::new(
                    identity(key("model", Owner::Free, "double")),
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                    &unsupported,
                ),
                Err(Error::NotActive {
                    function: "model::double".to_owned(),
                    activity: unsupported,
                })
            );
        }
    }

    /// The `TargetSet::new` contract.
    mod target_set_new {
        use super::{identity, key};
        use crate::model::function::{
            CfgActivity, Error, ExplicitInputs, FunctionKey, Owner, SourceRange, TargetFunction,
            TargetSet, Visibility,
        };

        /// An active public target for the given key.
        fn target(function: FunctionKey) -> TargetFunction {
            TargetFunction::new(
                identity(function),
                Visibility::PublicContract,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("an active function is a valid target")
        }

        #[test]
        fn accepts_an_empty_set() {
            let set = TargetSet::new(Vec::new()).expect("an empty set builds");
            assert!(set.is_empty());
        }

        #[test]
        fn verifies_a_repeated_identity_exactly_once() {
            let function = key("model", Owner::Free, "double");
            let set = TargetSet::new(vec![target(function.clone()), target(function)])
                .expect("a repeated identity deduplicates");
            assert_eq!(set.len(), 1);
        }

        #[test]
        fn orders_targets_canonically_regardless_of_input_order() {
            let first = key("model", Owner::Free, "alpha");
            let second = key("model", Owner::Free, "beta");
            let forward = TargetSet::new(vec![target(first.clone()), target(second.clone())])
                .expect("two targets build");
            let reversed =
                TargetSet::new(vec![target(second), target(first)]).expect("two targets build");
            assert_eq!(
                forward.targets().collect::<Vec<&TargetFunction>>(),
                reversed.targets().collect::<Vec<&TargetFunction>>()
            );
        }

        #[test]
        fn rejects_one_identity_occupying_two_spans() {
            let function = key("model", Owner::Free, "double");
            let mut moved = identity(function.clone());
            moved.span = SourceRange::new(64, 32).expect("the fixture span must build");
            let shifted = TargetFunction::new(
                moved,
                Visibility::PublicContract,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("an active function is a valid target");
            assert_eq!(
                TargetSet::new(vec![target(function), shifted]),
                Err(Error::IdentityConflict {
                    function: "model::double".to_owned(),
                })
            );
        }
    }

    /// The `PackageName::parse` contract.
    mod package_name_parse {
        use crate::model::function::{Error, MAX_CRATE_NAME_BYTES, PackageName};

        #[test]
        fn accepts_a_dashed_name() {
            let parsed = PackageName::parse("rust-test-isolator").expect("a dashed name parses");
            assert_eq!(parsed.text(), "rust-test-isolator");
        }

        #[test]
        fn rejects_an_empty_name() {
            assert_eq!(
                PackageName::parse(""),
                Err(Error::Empty {
                    domain: "package name"
                })
            );
        }

        #[test]
        fn rejects_a_leading_digit() {
            assert_eq!(
                PackageName::parse("1crate"),
                Err(Error::Malformed {
                    domain: "package name",
                    detail: "a name starts with an ASCII letter".to_owned(),
                })
            );
        }

        #[test]
        fn rejects_a_path_separator() {
            assert_eq!(
                PackageName::parse("a/b"),
                Err(Error::Malformed {
                    domain: "package name",
                    detail: "character '/' is not allowed in a name".to_owned(),
                })
            );
        }

        #[test]
        fn rejects_one_byte_past_the_longest_name() {
            let length = MAX_CRATE_NAME_BYTES.wrapping_add(1);
            assert_eq!(
                PackageName::parse(&"a".repeat(length)),
                Err(Error::TooLong {
                    domain: "package name",
                    limit: MAX_CRATE_NAME_BYTES,
                    length,
                })
            );
        }
    }

    /// The `CfgActivity::outcome` contract.
    mod cfg_activity_outcome {
        use super::inactive;
        use crate::model::function::{CfgActivity, PredicateEvidence};
        use crate::source::config::Activity;

        #[test]
        fn an_active_item_reports_the_active_outcome() {
            assert_eq!(CfgActivity::Active.outcome(), Activity::Active);
        }

        #[test]
        fn an_inactive_item_reports_the_inactive_outcome() {
            assert_eq!(inactive().outcome(), Activity::Inactive);
        }

        #[test]
        fn an_undecidable_item_reports_the_unknown_outcome() {
            let unsupported = CfgActivity::Unsupported {
                predicate: PredicateEvidence::new("custom_flag")
                    .expect("the fixture predicate must record"),
            };
            assert_eq!(unsupported.outcome(), Activity::Unknown);
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "generated fixtures fail by panicking; the harness reports the message"
)]
mod proptests {
    mod visibility {
        mod name {
            use crate::model::function::Visibility;
            use proptest::prelude::*;
            proptest! {
                #[test]
                fn names_every_generated_contract_surface((surface, expected) in prop_oneof![Just((Visibility::BinaryEntrypoint, "binary-entrypoint")), Just((Visibility::PublicContract, "public")), Just((Visibility::PrivateImplementation, "private"))]) {
                    prop_assert_eq!(surface.name(), expected);
                }
            }
        }
    }
    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::function::{CfgActivity, Error};
                    use proptest::prelude::*;
                    proptest! {
                        #[test]
                        fn retains_generated_identity_error_details(text in any::<String>(), size in any::<usize>(), limit in any::<usize>(), start in any::<u32>(), length in any::<u32>()) {
                            prop_assume!(size != limit);
                            let cases = [
                                (Error::InvalidEntrypoint { function: text.clone() }, format!("{text} is not a root binary entrypoint")),
                                (Error::Empty { domain: "identifier" }, "identifier must not be empty".to_owned()),
                                (Error::TooLong { domain: "identifier", limit, length: size }, format!("identifier is {size}, above the limit of {limit}")),
                                (Error::Malformed { domain: "identifier", detail: text.clone() }, format!("identifier is malformed: {text}")),
                                (Error::SpanOverflow { start, length }, format!("a span starting at {start} with length {length} ends past the source carrier")),
                                (Error::NotActive { function: text.clone(), activity: CfgActivity::Active }, format!("{text} is active under the effective build configuration")),
                                (Error::IdentityConflict { function: text.clone() }, format!("two targets named {text} occupy different source")),
                            ];
                            for (error, expected) in cases { prop_assert_eq!(error.to_string(), expected); }
                        }
                    }
                }
            }
        }
    }
    mod target_function {
        mod binary_entrypoint {
            use crate::discover::current::test_binary_entrypoint;
            use crate::model::function::{ExplicitInputs, Visibility};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_each_generated_parser_confirmed_target(
                    package in "[a-z][a-z0-9_]{0,7}",
                    name in "[a-z][a-z0-9_]{0,7}",
                ) {
                    let target = test_binary_entrypoint(&package, &name);

                    prop_assert_eq!(target.key().target.package.text(), package);
                    prop_assert_eq!(target.key().target.name.text(), name);
                    prop_assert_eq!(target.key().qualified(), "main");
                    prop_assert_eq!(target.visibility(), Visibility::BinaryEntrypoint);
                    prop_assert_eq!(target.explicit_inputs(), ExplicitInputs::None);
                }
            }
        }

        mod new {
            use crate::model::function::tests::{entrypoint_fixture_key, identity};
            use crate::model::function::{
                CfgActivity, Error, ExplicitInputs, TargetFunction, Visibility,
            };
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn refuses_generated_public_entrypoint_admission(
                    binary in any::<bool>(),
                    root in any::<bool>(),
                    free in any::<bool>(),
                    main in any::<bool>(),
                    explicit_inputs in prop_oneof![Just(ExplicitInputs::None), Just(ExplicitInputs::Present)],
                ) {
                    let key = entrypoint_fixture_key((binary, root, free, main));
                    let qualified = key.qualified();

                    let result = TargetFunction::new(identity(key), Visibility::BinaryEntrypoint, explicit_inputs, &CfgActivity::Active);

                    prop_assert_eq!(result, Err(Error::InvalidEntrypoint { function: qualified }));
                }
            }
        }
    }

    mod function_key {
        mod has_entrypoint_shape {
            use crate::model::function::tests::entrypoint_fixture_key;
            use proptest::prelude::*;
            proptest! {
                #[test]
                fn checks_generated_identity_combinations(binary in any::<bool>(), root in any::<bool>(), free in any::<bool>(), main in any::<bool>()) {
                    let key = entrypoint_fixture_key((binary,root,free,main));
                    prop_assert_eq!(key.has_entrypoint_shape(), binary && root && free && main);
                }
            }
        }
    }

    use crate::model::function::MAX_TRAIT_ARGUMENTS;
    use proptest::{collection, prelude::*};

    fn type_path() -> impl Strategy<Value = String> {
        collection::vec("[A-Za-z][A-Za-z0-9_]{0,7}", 1..=4).prop_map(|segments| segments.join("::"))
    }

    fn nominal_path() -> BoxedStrategy<(String, Vec<String>)> {
        let max_size = u32::try_from(MAX_TRAIT_ARGUMENTS)
            .expect("the fixed recursive node ceiling must fit the strategy carrier");
        type_path()
            .prop_map(|path| {
                let carrier = path.split("::").map(str::to_owned).collect();
                (path, carrier)
            })
            .prop_recursive(max_size, max_size, 4, |inner| {
                (type_path(), collection::vec(inner, 1..=MAX_TRAIT_ARGUMENTS)).prop_map(
                    |(path, arguments)| {
                        let rendered_arguments = arguments
                            .iter()
                            .map(|(text, _carrier)| text.as_str())
                            .collect::<Vec<_>>()
                            .join(",");
                        let carrier = path.split("::").map(str::to_owned).collect();
                        (format!("{path}<{rendered_arguments}>"), carrier)
                    },
                )
            })
            .prop_filter(
                "the recursive argument forest fits the model ceiling",
                |(text, _carrier)| {
                    text.bytes()
                        .filter(|byte| matches!(*byte, b'<' | b','))
                        .count()
                        <= MAX_TRAIT_ARGUMENTS
                },
            )
            .boxed()
    }

    fn trait_path() -> BoxedStrategy<String> {
        let extended =
            ("Input[A-Z][a-z]{0,5}", "life[a-z]{1,5}").prop_flat_map(|(input, lifetime)| {
                prop_oneof![
                    Just(format!("Convert<&{input}>")),
                    Just(format!("Convert<&mut {input}>")),
                    Just(format!("Convert<&'{lifetime} {input}>")),
                    Just(format!("Convert<&'static mut {input}>")),
                    Just(format!("Convert<'_,&'_ {input}>")),
                    Just(format!(
                        "Convert<'{lifetime},&mut &{input},Wrapper<&'{lifetime} {input}>>"
                    )),
                ]
            });
        prop_oneof![nominal_path().prop_map(|(text, _carrier)| text), extended].boxed()
    }

    mod type_path {
        mod parse {
            use crate::model::function::{Error, MAX_PATH_COMPONENTS, TypePath};
            use proptest::{collection, prelude::*};

            const MIN_EXCESS: usize = 1;

            proptest! {
                #[test]
                fn round_trips_every_generated_supported_path(
                    segments in collection::vec(
                        "[A-Za-z][A-Za-z0-9_]{0,7}",
                        1..=4,
                    ),
                ) {
                    let text = segments.join("::");

                    let path = TypePath::parse(&text)
                        .expect("the generated supported type path must parse");

                    prop_assert_eq!(path.to_string(), text);
                }

                #[test]
                fn rejects_every_generated_path_beyond_the_depth_ceiling(
                    excess in MIN_EXCESS..=4,
                    component in "[A-Za-z][A-Za-z0-9_]{0,7}",
                ) {
                    let length = MAX_PATH_COMPONENTS
                        .checked_add(excess)
                        .expect("the generated depth must fit");
                    let text = vec![component; length].join("::");

                    let result = TypePath::parse(&text);

                    prop_assert_eq!(
                        result,
                        Err(Error::TooLong {
                            domain: "type path depth",
                            limit: MAX_PATH_COMPONENTS,
                            length,
                        })
                    );
                }

                #[test]
                fn rejects_every_generated_invalid_head_and_tail(
                    suffix in "[A-Za-z][A-Za-z0-9_]{0,7}",
                ) {
                    let invalid_head = TypePath::parse(&format!("0{suffix}"));
                    let invalid_tail = TypePath::parse(&format!("Valid::0{suffix}"));

                    prop_assert!(invalid_head.is_err());
                    prop_assert!(invalid_tail.is_err());
                }
            }
        }

        mod segments {
            use crate::model::function::TypePath;
            use proptest::{collection, prelude::*};

            proptest! {
                #[test]
                fn retains_every_generated_component(
                    expected in collection::vec(
                        "[A-Za-z][A-Za-z0-9_]{0,7}",
                        1..=4,
                    ),
                ) {
                    let text = expected.join("::");
                    let path = TypePath::parse(&text)
                        .expect("the generated supported type path must parse");

                    let segments = path
                        .segments()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>();

                    prop_assert_eq!(segments, expected);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::type_path;
                    use crate::model::function::TypePath;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_every_generated_supported_path(text in type_path()) {
                            let path = TypePath::parse(&text)
                                .expect("the generated supported type path must parse");

                            let rendered = path.to_string();

                            prop_assert_eq!(rendered, text);
                        }
                    }
                }
            }
        }
    }

    mod trait_path {
        mod has_extended_arguments {
            use crate::model::function::TraitPath;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn finds_nested_extended_nodes(depth in usize::MIN..=8, lifetime in any::<bool>()) {
                    let mut argument = if lifetime { "'a".to_owned() } else { "&Input".to_owned() };
                    for _ in 0..depth {
                        argument = format!("Wrapper<{argument}>");
                    }
                    let parsed = TraitPath::parse(&format!("Convert<{argument}>"))
                        .expect("bounded nested arguments");
                    prop_assert!(parsed.has_extended_arguments());
                    prop_assert!(!parsed.without_arguments().has_extended_arguments());
                    let owned = TraitPath::parse("Convert<Outer<Inner>,Input>").expect("nominal owner");
                    prop_assert!(!owned.has_extended_arguments());
                }
            }
        }

        mod base_segments {
            use super::super::trait_path;
            use crate::model::function::TraitPath;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_exactly_the_generated_base_components(text in trait_path()) {
                    let expected = text
                        .split_once('<')
                        .map_or(text.as_str(), |(base, _arguments)| base)
                        .split("::")
                        .collect::<Vec<_>>();
                    let path = TraitPath::parse(&text)
                        .expect("the generated trait path must parse");

                    let observed = path
                        .base_segments()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>();

                    prop_assert_eq!(observed, expected);
                }
            }
        }

        mod argument_carrier_segments {
            use super::super::nominal_path;
            use crate::model::function::{MAX_TRAIT_ARGUMENTS, TraitPath};
            use proptest::{collection, prelude::*};

            proptest! {
                #[test]
                fn preserves_reference_markers_and_erases_lifetime_components(
                    input in "Input[A-Z][a-z]{0,5}", lifetime in "life[a-z]{1,5}",
                ) {
                    let text = format!("Convert<'{lifetime},&'{lifetime} mut &{input},&{input},Wrapper<&{input}>>");
                    let path = TraitPath::parse(&text).expect("bounded reference carriers");
                    let actual = path.argument_carrier_segments().map(|part| part.to_string()).collect::<Vec<_>>();
                    prop_assert_eq!(actual, vec!["mut_ref".to_owned(), "shared_ref".to_owned(), input.clone(),
                        "shared_ref".to_owned(), input, "Wrapper".to_owned()]);
                    let lifetimes = TraitPath::parse(&format!("Convert<'{lifetime},'static,'_>"))
                        .expect("lifetime-only arguments");
                    prop_assert_eq!(lifetimes.argument_carrier_segments().count(), 0);
                }

                #[test]
                fn preserves_every_top_level_carrier_path_in_order(
                    arguments in collection::vec(nominal_path(), 0..=4).prop_filter(
                        "the complete top-level argument forest fits the model ceiling",
                        |arguments| {
                            arguments
                                .iter()
                                .map(|(text, _carrier)| {
                                    text.bytes()
                                        .filter(|byte| matches!(*byte, b'<' | b','))
                                        .count()
                                        .wrapping_add(1)
                                })
                                .sum::<usize>()
                                <= MAX_TRAIT_ARGUMENTS
                        },
                    ),
                ) {
                    let rendered_arguments = arguments
                        .iter()
                        .map(|(text, _carrier)| text.as_str())
                        .collect::<Vec<_>>();
                    let text = if rendered_arguments.is_empty() {
                        "Convert".to_owned()
                    } else {
                        format!("Convert<{}>", rendered_arguments.join(","))
                    };
                    let path = TraitPath::parse(&text)
                        .expect("the generated trait path must parse");
                    let expected = arguments
                        .iter()
                        .flat_map(|(_text, carrier)| carrier.iter().cloned())
                        .collect::<Vec<_>>();

                    let observed = path
                        .argument_carrier_segments()
                        .map(|component| component.to_string())
                        .collect::<Vec<_>>();

                    prop_assert_eq!(observed, expected);
                }
            }
        }

        mod parse {
            use super::super::trait_path;
            use crate::model::function::{Error, MAX_TRAIT_ARGUMENTS, TraitPath};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn refuses_generated_malformed_reference_arguments(lifetime in "life[a-z]{1,5}") {
                    let cases = [
                        (format!("From<&'{lifetime}>"), "reference lifetime"),
                        ("From<&mut>".to_owned(), "reference referent"),
                        (format!("From<&'{lifetime} mut>"), "reference referent"),
                        ("From<'mut>".to_owned(), "lifetime"),
                        ("From<&'self Input>".to_owned(), "lifetime"),
                        ("From<&' Input>".to_owned(), "identifier"),
                        (format!("From<'0{lifetime}>"), "identifier"),
                    ];
                    for (text, expected_domain) in cases {
                        let error = TraitPath::parse(&text).expect_err("malformed arguments refuse");
                        prop_assert!(matches!(error,
                            Error::Malformed { domain, .. } | Error::Empty { domain }
                            if domain == expected_domain
                        ), "wrong refusal domain for {}", text);
                    }
                }

                #[test]
                fn enforces_reference_lifetime_node_boundaries(lifetime in "life[a-z]{1,5}") {
                    for accepted in [format!("From<{}Input>", "&".repeat(15)),
                        format!("From<{}&'{lifetime} Input>", "&".repeat(13)),
                        format!("Convert<{}>", vec![format!("'{lifetime}"); 16].join(","))] {
                        let parsed = TraitPath::parse(&accepted).expect("exact node ceiling");
                        prop_assert_eq!(parsed.to_string(), accepted);
                    }
                    for excessive in [format!("From<{}Input>", "&".repeat(16)),
                        format!("From<{}&'{lifetime} Input>", "&".repeat(14)),
                        format!("From<{}&'{lifetime} Input>", "&".repeat(15)),
                        format!("Convert<{}>", vec![format!("'{lifetime}"); 17].join(","))] {
                        prop_assert_eq!(TraitPath::parse(&excessive), Err(Error::TooLong {
                            domain: "trait generic argument count", limit: MAX_TRAIT_ARGUMENTS, length: 17,
                        }));
                    }
                }

                #[test]
                fn round_trips_reference_chains(depth in usize::MIN..=5, mutable in any::<bool>(), lifetime in "life[a-z]{1,6}") {
                    for explicit in ["static", "_", lifetime.as_str()] {
                        let text = format!("Convert<'{explicit},&'{explicit} Input>");
                        let parsed = TraitPath::parse(&text).expect("explicit lifetime spelling");
                        prop_assert_eq!(parsed.to_string(), text);
                    }
                    let prefix = if mutable { "mut " } else { "" };
                    let text = format!("Convert<'{lifetime},{}&'{lifetime} {prefix}Input>", "&".repeat(depth));
                    let parsed = TraitPath::parse(&text).expect("bounded references must parse");
                    prop_assert_eq!(parsed.to_string(), text);
                    prop_assert_eq!(TraitPath::parse(&parsed.to_string()), Ok(parsed));
                }

                #[test]
                fn round_trips_every_generated_supported_path(text in trait_path()) {
                    let path = TraitPath::parse(&text)
                        .expect("the generated supported trait path must parse");

                    let rendered = path.to_string();

                    prop_assert_eq!(rendered, text);
                }

                #[test]
                fn rejects_every_fixed_unsupported_shape(
                    suffix in "[A-Za-z][A-Za-z0-9_]{0,7}",
                ) {
                    let excessive = vec![suffix.as_str(); MAX_TRAIT_ARGUMENTS + 1].join(",");
                    let cases = [
                        "0Trait".to_owned(),
                        "From<>".to_owned(),
                        "From<Error".to_owned(),
                        "Convert<,Error>".to_owned(),
                        "Convert<Error,>".to_owned(),
                        "Convert<Outer<Error>".to_owned(),
                        "Convert<Error>>".to_owned(),
                        "Convert<Outer<,Error>>".to_owned(),
                        "Convert<Outer<Error,>>".to_owned(),
                        "Convert<Outer<0Error>>".to_owned(),
                        "From<0Error>".to_owned(),
                        "Array<3>".to_owned(),
                        "Iterator<Item=u8>".to_owned(),
                        "Fn()".to_owned(),
                        "From<<T as Trait>::Associated>".to_owned(),
                        "From<(u8,u8)>".to_owned(),
                        "From<Outer<T>::Inner>".to_owned(),
                        "0Trait<Error>".to_owned(),
                        format!("Convert<{excessive}>"),
                    ];

                    for text in cases {
                        prop_assert!(
                            TraitPath::parse(&text).is_err(),
                            "unsupported path {text:?} must refuse",
                        );
                    }

                    let overflow = TraitPath::parse(&format!("Convert<{excessive}>"));
                    prop_assert_eq!(
                        overflow,
                        Err(Error::TooLong {
                            domain: "trait generic argument count",
                            limit: MAX_TRAIT_ARGUMENTS,
                            length: MAX_TRAIT_ARGUMENTS + 1,
                        })
                    );

                    let nested_overflow =
                        TraitPath::parse(&format!("Convert<Outer<{excessive}>>"));
                    prop_assert_eq!(
                        nested_overflow,
                        Err(Error::TooLong {
                            domain: "trait generic argument count",
                            limit: MAX_TRAIT_ARGUMENTS,
                            length: MAX_TRAIT_ARGUMENTS + 1,
                        })
                    );
                }

                #[test]
                fn accepts_every_generated_argument_count_ceiling(
                    suffix in "[A-Za-z][A-Za-z0-9_]{0,7}",
                ) {
                    let arguments = vec![suffix.as_str(); MAX_TRAIT_ARGUMENTS].join(",");
                    let text = format!("Convert<{arguments}>");

                    let parsed = TraitPath::parse(&text)
                        .expect("the generated argument-count ceiling must parse");

                    prop_assert_eq!(parsed.to_string(), text);
                }
            }
        }

        mod segments {
            use super::super::trait_path;
            use crate::model::function::TraitPath;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_reference_lifetime_identifiers_in_order(input in "Input[A-Z][a-z]{0,5}", lifetime in "life[a-z]{1,5}") {
                    let text = format!("Convert<'{lifetime},&'{lifetime} mut Outer<&{input},'static>,&Other>");
                    let path = TraitPath::parse(&text).expect("bounded references and lifetimes");
                    let actual = path.segments().map(ToString::to_string).collect::<Vec<_>>();
                    prop_assert_eq!(actual, vec!["Convert".to_owned(), lifetime.clone(), lifetime,
                        "Outer".to_owned(), input, "static".to_owned(), "Other".to_owned()]);
                }

                #[test]
                fn emits_only_identifier_components(text in trait_path()) {
                    let path = TraitPath::parse(&text)
                        .expect("the generated supported trait path must parse");

                    let segments = path
                        .segments()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>();

                    prop_assert!(!segments.is_empty());
                    let valid = segments.iter().all(|segment| {
                        segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    });

                    prop_assert_eq!(valid, true);
                }

                #[test]
                fn preserves_recursive_sibling_order(
                    left in "[A-Z][A-Za-z0-9_]{0,7}",
                    right in "[A-Z][A-Za-z0-9_]{0,7}",
                ) {
                    prop_assume!(left != right);
                    let forward_text = format!("Convert<Outer<{left}>,Outer<{right}>>");
                    let reverse_text = format!("Convert<Outer<{right}>,Outer<{left}>>");
                    let forward = TraitPath::parse(&forward_text)
                        .expect("the forward recursive siblings must parse");
                    let reverse = TraitPath::parse(&reverse_text)
                        .expect("the reversed recursive siblings must parse");

                    let forward_segments = forward
                        .segments()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>();
                    let reverse_segments = reverse
                        .segments()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>();

                    prop_assert_ne!(&forward, &reverse);
                    prop_assert_ne!(forward_segments, reverse_segments);
                    prop_assert_eq!(forward_text, forward.to_string());
                    prop_assert_eq!(reverse_text, reverse.to_string());
                }
            }
        }

        mod without_arguments {
            use super::super::trait_path;
            use crate::model::function::TraitPath;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_every_generated_base_and_removes_every_argument(
                    text in trait_path(),
                ) {
                    let expected = text
                        .split_once('<')
                        .map_or(text.as_str(), |(base, _arguments)| base);
                    let path = TraitPath::parse(&text)
                        .expect("the generated trait path must parse");

                    let projected = path.without_arguments().to_string();

                    prop_assert_eq!(projected, expected);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::trait_path;
                    use crate::model::function::TraitPath;
                    use core::fmt::{self, Write as _};
                    use proptest::prelude::*;

                    struct RefusingWriter {
                        accepted: usize,
                    }

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the provided defaults route every write through write_str"
                    )]
                    impl fmt::Write for RefusingWriter {
                        fn write_str(&mut self, _text: &str) -> fmt::Result {
                            match self.accepted.checked_sub(1) {
                                Some(remaining) => {
                                    self.accepted = remaining;
                                    Ok(())
                                }
                                None => Err(fmt::Error),
                            }
                        }
                    }

                    proptest! {
                        #[test]
                        fn renders_every_generated_supported_path(text in trait_path()) {
                            let path = TraitPath::parse(&text)
                                .expect("the generated supported trait path must parse");

                            let rendered = path.to_string();

                            prop_assert_eq!(rendered, text);
                        }

                        #[test]
                        fn propagates_every_reference_write_boundary(lifetime in "life[a-z]{1,5}") {
                            let text = format!("Convert<'{lifetime},&'static mut &Input>");
                            let path = TraitPath::parse(&text).expect("bounded reference arguments");
                            for accepted in 0..13 {
                                let mut sink = RefusingWriter { accepted };
                                prop_assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
                            }
                            let mut sink = RefusingWriter { accepted: 13 };
                            prop_assert_eq!(write!(sink, "{path}"), Ok(()));
                            prop_assert_eq!(path.to_string(), text);
                        }

                        #[test]
                        fn propagates_every_fixed_generic_write_boundary(
                            suffix in "[A-Za-z][A-Za-z0-9_]{0,7}",
                        ) {
                            let plain = TraitPath::parse(&format!("Display{suffix}"))
                                .expect("the generated plain trait must parse");
                            prop_assert_eq!(plain.to_string(), format!("Display{suffix}"));

                            let generic = TraitPath::parse(&format!(
                                "Convert{suffix}<Source,Target>"
                            ))
                            .expect("the generated generic trait must parse");
                            for accepted in 0..=5 {
                                let mut sink = RefusingWriter { accepted };
                                let result = write!(sink, "{generic}");
                                prop_assert_eq!(result, Err(fmt::Error));
                            }
                            let single = TraitPath::parse(&format!("From{suffix}<Error>"))
                                .expect("the generated single-argument trait must parse");
                            let mut closing = RefusingWriter { accepted: 3 };
                            prop_assert_eq!(write!(closing, "{single}"), Err(fmt::Error));
                            prop_assert_eq!(
                                generic.to_string(),
                                format!("Convert{suffix}<Source,Target>"),
                            );
                        }
                    }
                }
            }
        }
    }
}
