//! Test inventory and contract identity (ARCHITECTURE Section 4.3).
//!
//! A test name is a sequence of identifiers rather than a string, so
//! whitespace, separators, and the filterset metacharacters that
//! would break the exact-selection projection of IDEA Section 5.3 are
//! unrepresentable rather than filtered.
//!
//! The test class is carried in the type rather than in a field. A
//! contract prefix and a contract set are parameterized by a class
//! marker, so the class module name is read from the marker and a
//! value whose stored class disagrees with its rendered prefix cannot
//! exist. The payoff arrives in task planning: a coverage task that
//! mixes classes, or a mutation task gated by property tests, is a
//! type error rather than a runtime check.
//!
//! Three invariants have no constructive shape and are checked in
//! [`crate::model::contract::ContractSet::new`], with the failing audit condition recorded
//! there: a contract set is non-empty and bounded (cardinality is a
//! predicate, not a shape), every selected test lies below the
//! contract prefix, and the prefix names the target's own source
//! module. The last is what stops a private target from being
//! verified through some unrelated module's public contracts.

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
    reason = "items follow the composition order from test name to contract set"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 4.3 names these types; the model keeps the documented spelling"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::model::function::{
    Error as FunctionError, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetName,
};
use core::cmp::Ordering;
use core::error;
use core::fmt;
use core::hash::Hash;
use core::iter;
use core::marker::PhantomData;
use std::collections::BTreeSet;

/// The greatest accepted number of components in one test name.
/// Estimated from the deepest `module::class::contract::case`
/// nesting the adopted convention produces.
pub const MAX_NAME_COMPONENTS: usize = 32;

/// The greatest accepted length of one runner binary ID, in bytes.
/// Estimated as a package name plus a target name plus a separator.
pub const MAX_BINARY_ID_BYTES: usize = 160;

/// The greatest accepted number of tests in one contract set.
/// Estimated: a contract with more cases than this is a suite, not a
/// contract, and the bound keeps one rendered filterset finite.
pub const MAX_CONTRACT_TESTS: usize = 4096;

/// One failure while parsing or composing contract identity.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the contract-identity refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A component of a name is outside the identifier grammar.
    Identity {
        /// The underlying identity failure.
        source: FunctionError,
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
    /// A selected test does not lie below the contract prefix, so the
    /// convention does not prove it belongs to the target.
    OutsidePrefix {
        /// The contract prefix, rendered.
        prefix: String,
        /// The refused test name, rendered.
        test: String,
    },
    /// A contract prefix names a module other than the target's own
    /// source module.
    ForeignModule {
        /// The target's source module, rendered.
        target_module: String,
        /// The prefix's module, rendered.
        prefix_module: String,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Identity { source } => write!(f, "contract identity is malformed: {source}"),
            Self::Empty { domain } => write!(f, "{domain} must not be empty"),
            Self::TooLong {
                domain,
                limit,
                length,
            } => write!(f, "{domain} is {length}, above the limit of {limit}"),
            Self::Malformed { domain, detail } => {
                write!(f, "{domain} is malformed: {detail}")
            }
            Self::OutsidePrefix { prefix, test } => write!(
                f,
                "test {test} does not lie below the contract prefix {prefix}"
            ),
            Self::ForeignModule {
                target_module,
                prefix_module,
            } => write!(
                f,
                "a contract in module {prefix_module} cannot scope a target in module \
                 {target_module}"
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
            Self::Identity { source } => Some(source),
            Self::Empty { .. }
            | Self::TooLong { .. }
            | Self::Malformed { .. }
            | Self::OutsidePrefix { .. }
            | Self::ForeignModule { .. } => None,
        }
    }
}

impl From<FunctionError> for Error {
    #[inline]
    fn from(source: FunctionError) -> Self {
        Self::Identity { source }
    }
}

/// One of the two test classes of IDEA Section 3.
#[expect(
    clippy::exhaustive_enums,
    reason = "the adopted convention of IDEA Section 3 names exactly two classes: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TestClass {
    /// Unit tests, which live below `mod tests`.
    Unit,
    /// Property tests, which live below `mod proptests`.
    Property,
}

impl TestClass {
    /// The convention's module name for this class.
    #[inline]
    #[must_use]
    pub const fn module_name(self) -> &'static str {
        match self {
            Self::Unit => "tests",
            Self::Property => "proptests",
        }
    }

    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unit => "unit",
            Self::Property => "property",
        }
    }
}

impl fmt::Display for TestClass {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A type-level test class.
///
/// Implementors are the two zero-sized markers below. Carrying the
/// class in the type rather than in a field is what makes a
/// class-mixing contract scope a compile error in task planning.
pub trait ClassTag: Clone + Copy + fmt::Debug + Eq + Ord + Hash {
    /// The class this marker names.
    const CLASS: TestClass;
}

/// The unit-test class marker.
#[expect(
    clippy::exhaustive_structs,
    reason = "a class marker is zero-sized by design: it carries no components to extend"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Unit;

impl ClassTag for Unit {
    const CLASS: TestClass = TestClass::Unit;
}

/// The property-test class marker.
#[expect(
    clippy::exhaustive_structs,
    reason = "a class marker is zero-sized by design: it carries no components to extend"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Property;

impl ClassTag for Property {
    const CLASS: TestClass = TestClass::Property;
}

/// One fully qualified test name.
///
/// A name is at least one identifier, so emptiness is unrepresentable
/// and no rendered name can carry a character the exact-selection
/// projection would have to escape.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TestName {
    /// The first component, which always exists.
    head: Identifier,
    /// The remaining components in order.
    tail: Vec<Identifier>,
}

impl TestName {
    /// Parses a `::`-joined test name.
    ///
    /// # Errors
    ///
    /// Returns an error when the name is empty, carries more than
    /// [`MAX_NAME_COMPONENTS`] components, or holds a component
    /// outside the identifier grammar.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        // Splitting at the first separator keeps the head total: text
        // carrying no separator is its own head, so there is no empty
        // component sequence left for the head to refuse.
        let (first, rest) = text
            .split_once("::")
            .map_or((text, None), |(before, after)| (before, Some(after)));
        let head = Identifier::parse(first)?;
        let tail = rest
            .into_iter()
            .flat_map(|remainder| remainder.split("::"))
            .map(Identifier::parse)
            .collect::<Result<Vec<Identifier>, FunctionError>>()?;
        if tail.len() >= MAX_NAME_COMPONENTS {
            return Err(Error::TooLong {
                domain: "test name depth",
                limit: MAX_NAME_COMPONENTS,
                length: tail.len().wrapping_add(1),
            });
        }
        Ok(Self { head, tail })
    }

    /// The components in order, starting with the head.
    #[inline]
    pub fn components(&self) -> impl Iterator<Item = &Identifier> {
        iter::once(&self.head).chain(self.tail.iter())
    }
}

impl fmt::Display for TestName {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.head)?;
        for component in &self.tail {
            write!(f, "::{component}")?;
        }
        Ok(())
    }
}

/// The kind of Cargo target one test binary was built from.
#[expect(
    clippy::exhaustive_enums,
    reason = "the runner's binary kinds are closed by PLAN Stage 0.5: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BinaryKind {
    /// The package's library test binary.
    Library,
    /// A binary target's test binary.
    Binary,
    /// An integration test target.
    Test,
}

impl BinaryKind {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Library => "lib",
            Self::Binary => "bin",
            Self::Test => "test",
        }
    }
}

/// The runner's own identifier for one test binary.
///
/// The runner owns this spelling, so the model keeps it as validated
/// text and Stage 4 checks it back against structured inventory
/// rather than deriving it here.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunnerBinaryId(String);

impl RunnerBinaryId {
    /// Parses one runner binary ID.
    ///
    /// # Errors
    ///
    /// Returns an error when the ID is empty, longer than
    /// [`MAX_BINARY_ID_BYTES`], or holds a character outside the
    /// alphanumeric, dash, underscore, and nextest separator grammar.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Err(Error::Empty {
                domain: "runner binary ID",
            });
        }
        if text.len() > MAX_BINARY_ID_BYTES {
            return Err(Error::TooLong {
                domain: "runner binary ID length",
                limit: MAX_BINARY_ID_BYTES,
                length: text.len(),
            });
        }
        if let Some(refused) = text.chars().find(|character| {
            !character.is_ascii_alphanumeric() && !matches!(*character, '-' | '_' | ':' | '/')
        }) {
            return Err(Error::Malformed {
                domain: "runner binary ID",
                detail: format!("character {refused:?} is not allowed in a binary ID"),
            });
        }
        Ok(Self(text.to_owned()))
    }

    /// The ID text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RunnerBinaryId {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One test binary's identity (ARCHITECTURE Section 4.3).
#[expect(
    clippy::exhaustive_structs,
    reason = "a test binary is exactly its package, target, kind, and runner ID: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TestBinaryId {
    /// The owning package.
    pub package: PackageName,
    /// The Cargo target the binary was built from.
    pub target: TargetName,
    /// The binary kind.
    pub kind: BinaryKind,
    /// The runner's own identifier for the binary.
    pub runner_id: RunnerBinaryId,
}

impl fmt::Display for TestBinaryId {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.runner_id)
    }
}

/// One exactly identified test (ARCHITECTURE Section 4.3).
#[expect(
    clippy::exhaustive_structs,
    reason = "a test is exactly its binary and its name: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TestId {
    /// The binary the test lives in.
    pub binary: TestBinaryId,
    /// The exact fully qualified test name.
    pub name: TestName,
}

impl fmt::Display for TestId {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { binary, name } = self;
        write!(f, "{binary}::{name}")
    }
}

/// The validated module prefix one public contract's tests live below
/// (ARCHITECTURE Section 4.3).
///
/// The class module segment is rendered from the type parameter, so
/// the prefix cannot name `tests` while claiming the property class.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContractPrefix<Class: ClassTag> {
    /// The source module the contract's tests live in.
    module_path: ModulePath,
    /// The owner-qualified namespace between the class and function.
    owner_path: Vec<Identifier>,
    /// The top-level trait carriers after the public function name.
    suffix_path: Vec<Identifier>,
    /// The pre-generic-owner namespace retained for frozen evidence schemas.
    legacy_owner_path: Vec<Identifier>,
    /// The public contract's function name.
    contract: Identifier,
    /// The class this prefix belongs to.
    class: PhantomData<Class>,
}

impl<Class: ClassTag> ContractPrefix<Class> {
    /// Builds one contract prefix from already validated parts.
    #[inline]
    #[must_use]
    pub const fn new(module_path: ModulePath, contract: Identifier) -> Self {
        Self {
            module_path,
            owner_path: Vec::new(),
            suffix_path: Vec::new(),
            legacy_owner_path: Vec::new(),
            contract,
            class: PhantomData,
        }
    }

    /// Projects one structured function identity to its contract
    /// namespace.
    ///
    /// # Errors
    ///
    /// Returns an error when an owner component cannot be projected
    /// to a bounded identifier or the resulting namespace leaves no
    /// room for exactly one test-name leaf.
    #[inline]
    pub fn for_function(key: &FunctionKey) -> Result<Self, Error> {
        let snake_case = |identifier: &Identifier| {
            let bytes = identifier.text().as_bytes();
            let mut projected = String::with_capacity(bytes.len());
            for (position, byte) in bytes.iter().copied().enumerate() {
                if byte.is_ascii_uppercase() {
                    let previous = position.checked_sub(1).and_then(|index| bytes.get(index));
                    let next = bytes.get(position.wrapping_add(1));
                    let starts_word = previous.is_some_and(|candidate| {
                        candidate.is_ascii_lowercase()
                            || candidate.is_ascii_digit()
                            || (candidate.is_ascii_uppercase()
                                && next.is_some_and(u8::is_ascii_lowercase))
                    });
                    if starts_word {
                        projected.push('_');
                    }
                    projected.push(char::from(byte.to_ascii_lowercase()));
                } else {
                    projected.push(char::from(byte));
                }
            }
            Identifier::parse(&projected)
        };
        let (owner_path, suffix_path, legacy_owner_path) = match &key.owner {
            Owner::Free => (Vec::new(), Vec::new(), Vec::new()),
            Owner::Inherent { type_path } => {
                let path = type_path
                    .segments()
                    .map(snake_case)
                    .collect::<Result<Vec<_>, _>>()?;
                (path.clone(), Vec::new(), path)
            }
            Owner::Trait {
                trait_path,
                type_path,
            } => {
                let type_components = type_path
                    .segments()
                    .map(snake_case)
                    .collect::<Result<Vec<_>, _>>()?;
                let trait_components = trait_path
                    .base_segments()
                    .map(snake_case)
                    .collect::<Result<Vec<_>, _>>()?;
                let suffix = trait_path
                    .argument_carrier_segments()
                    .map(|component| snake_case(&component))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut legacy = type_components.clone();
                legacy.extend(trait_components.iter().cloned());
                let mut current = type_components;
                let matching_trait_method = trait_components.last() == Some(&key.name);
                let retained_trait_depth = if matching_trait_method {
                    trait_components.len().wrapping_sub(1)
                } else {
                    trait_components.len()
                };
                current.extend(trait_components.iter().take(retained_trait_depth).cloned());
                (current, suffix, legacy)
            }
        };
        let prefix_depth = key
            .module_path
            .components()
            .len()
            .wrapping_add(1)
            .wrapping_add(owner_path.len())
            .wrapping_add(1)
            .wrapping_add(suffix_path.len());
        let test_depth = prefix_depth.wrapping_add(1);
        if test_depth > MAX_NAME_COMPONENTS {
            return Err(Error::TooLong {
                domain: "projected test name depth",
                limit: MAX_NAME_COMPONENTS,
                length: test_depth,
            });
        }
        Ok(Self {
            module_path: key.module_path.clone(),
            owner_path,
            suffix_path,
            legacy_owner_path,
            contract: key.name.clone(),
            class: PhantomData,
        })
    }

    /// The source module the contract's tests live in.
    #[inline]
    #[must_use]
    pub const fn module_path(&self) -> &ModulePath {
        &self.module_path
    }

    /// The public contract's function name.
    #[inline]
    #[must_use]
    pub const fn contract(&self) -> &Identifier {
        &self.contract
    }

    /// The class this prefix belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> TestClass {
        Class::CLASS
    }

    /// Reuses this structural namespace for another contract class.
    #[inline]
    #[must_use]
    pub fn for_class<Other>(&self) -> ContractPrefix<Other>
    where
        Other: ClassTag,
    {
        ContractPrefix {
            module_path: self.module_path.clone(),
            owner_path: self.owner_path.clone(),
            suffix_path: self.suffix_path.clone(),
            legacy_owner_path: self.legacy_owner_path.clone(),
            contract: self.contract.clone(),
            class: PhantomData,
        }
    }

    /// Projects this exact current namespace into the frozen legacy
    /// contract-prefix carrier.
    #[inline]
    #[must_use]
    #[expect(
        clippy::single_call_fn,
        reason = "legacy scope and evidence preflight share this typed projection boundary"
    )]
    pub(crate) fn legacy_projection(&self) -> LegacyContractPrefix<Class> {
        LegacyContractPrefix {
            module_path: self.module_path.clone(),
            owner_path: self.legacy_owner_path.clone(),
            contract: self.contract.clone(),
            class: PhantomData,
        }
    }

    /// Whether this namespace is equal to or a structural ancestor of
    /// another namespace in the same module and class.
    #[inline]
    #[must_use]
    pub fn is_prefix_of(&self, other: &Self) -> bool {
        if self.module_path != other.module_path {
            return false;
        }
        let mut other_components = other
            .owner_path
            .iter()
            .chain(iter::once(&other.contract))
            .chain(other.suffix_path.iter());
        self.owner_path
            .iter()
            .chain(iter::once(&self.contract))
            .chain(self.suffix_path.iter())
            .all(|component| other_components.next() == Some(component))
    }

    /// Whether a test name lies strictly below this prefix.
    ///
    /// A name equal to the prefix is not below it: the convention
    /// groups cases under the contract module, so a bare contract
    /// module is not itself a test.
    #[inline]
    #[must_use]
    pub fn covers(&self, name: &TestName) -> bool {
        let mut components = name.components();
        for expected in self.module_path.components() {
            if components.next() != Some(expected) {
                return false;
            }
        }
        if components.next().map(Identifier::text) != Some(Class::CLASS.module_name()) {
            return false;
        }
        for expected in &self.owner_path {
            if components.next() != Some(expected) {
                return false;
            }
        }
        if components.next() != Some(&self.contract) {
            return false;
        }
        for expected in &self.suffix_path {
            if components.next() != Some(expected) {
                return false;
            }
        }
        components.next().is_some() && components.next().is_none()
    }
}

impl<Class: ClassTag> fmt::Display for ContractPrefix<Class> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.module_path.is_root() {
            write!(f, "{}::", self.module_path)?;
        }
        write!(f, "{}", Class::CLASS.module_name())?;
        for owner in &self.owner_path {
            write!(f, "::{owner}")?;
        }
        write!(f, "::{}", self.contract)?;
        for suffix in &self.suffix_path {
            write!(f, "::{suffix}")?;
        }
        Ok(())
    }
}

/// One contract prefix after frozen legacy owner projection.
///
/// This carrier cannot accidentally retain a current-only suffix or
/// substitute a current owner path for the legacy owner path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct LegacyContractPrefix<Class: ClassTag> {
    /// The source module the contract's tests live in.
    module_path: ModulePath,
    /// The owner namespace frozen schemas retain.
    owner_path: Vec<Identifier>,
    /// The public contract's function name.
    contract: Identifier,
    /// The class this prefix belongs to.
    class: PhantomData<Class>,
}

impl<Class: ClassTag> LegacyContractPrefix<Class> {
    /// Compares projected prefixes only for structural ancestry preflight.
    ///
    /// The global [`Ord`] implementation remains the frozen legacy wire
    /// order. Flattening the owner and contract here makes every proper
    /// descendant interval contiguous without changing that published order.
    #[cfg_attr(
        test,
        expect(
            clippy::single_call_fn,
            reason = "the direct comparator contract is the sole same-module test call"
        )
    )]
    #[inline]
    #[must_use]
    pub(crate) fn structural_cmp(&self, other: &Self) -> Ordering {
        self.module_path.cmp(&other.module_path).then_with(|| {
            self.owner_path
                .iter()
                .chain(iter::once(&self.contract))
                .cmp(other.owner_path.iter().chain(iter::once(&other.contract)))
        })
    }
}

impl<Class: ClassTag> fmt::Display for LegacyContractPrefix<Class> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.module_path.is_root() {
            write!(f, "{}::", self.module_path)?;
        }
        write!(f, "{}", Class::CLASS.module_name())?;
        for owner in &self.owner_path {
            write!(f, "::{owner}")?;
        }
        write!(f, "::{}", self.contract)
    }
}

/// A proof that two exact current prefixes become a strict
/// ancestor/descendant pair under legacy projection.
///
/// The constructor accepts only projected order. Callers first quotient
/// equality and sort projected prefixes, so the reverse ancestry branch is
/// not representable here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LegacyContractPrefixWidening<Class: ClassTag> {
    /// The current prefix whose projection is the strict ancestor.
    current_ancestor: ContractPrefix<Class>,
    /// The current prefix whose projection is the strict descendant.
    current_descendant: ContractPrefix<Class>,
}

impl<Class: ClassTag> LegacyContractPrefixWidening<Class> {
    /// Constructs one proof from prefixes already ordered by their legacy
    /// projections.
    #[inline]
    #[must_use]
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the evidence preflight is the sole production proof constructor"
        )
    )]
    pub(crate) fn from_projected_order(
        current_ancestor: ContractPrefix<Class>,
        current_descendant: ContractPrefix<Class>,
    ) -> Option<Self> {
        let projected_ancestor = current_ancestor.legacy_projection();
        let projected_descendant = current_descendant.legacy_projection();
        let same_module = projected_ancestor.module_path == projected_descendant.module_path;
        let mut descendant_components = projected_descendant
            .owner_path
            .iter()
            .chain(iter::once(&projected_descendant.contract));
        let is_prefix = projected_ancestor
            .owner_path
            .iter()
            .chain(iter::once(&projected_ancestor.contract))
            .all(|component| descendant_components.next() == Some(component));
        (same_module && projected_ancestor != projected_descendant && is_prefix).then_some(Self {
            current_ancestor,
            current_descendant,
        })
    }
}

impl<Class: ClassTag> fmt::Display for LegacyContractPrefixWidening<Class> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let projected_ancestor = self.current_ancestor.legacy_projection();
        let projected_descendant = self.current_descendant.legacy_projection();
        write!(
            f,
            "current {} contract prefixes {} and {} to strict ancestor {} and descendant {}",
            Class::CLASS,
            self.current_ancestor,
            self.current_descendant,
            projected_ancestor,
            projected_descendant
        )
    }
}

/// The exact tests that satisfy one target function's contract in one
/// class (ARCHITECTURE Section 4.3).
///
/// IDEA Section 5.3 makes every present class non-empty; optional
/// absence is represented by the enclosing contract shape, never by
/// this set. The keyed carrier makes duplicates unrepresentable and
/// fixes the canonical selection order.
///
/// A public target is scoped by exactly one owner-qualified contract
/// prefix. A private target is scoped by every public contract prefix
/// in its module (ARCHITECTURE Section 8.3), so the scope is a
/// non-empty ordered set of prefixes rather than a single one, and a
/// test must lie below at least one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractSet<Class: ClassTag> {
    /// The target function this contract scopes.
    target: FunctionKey,
    /// The module prefixes the tests live below, in canonical order.
    prefixes: BTreeSet<ContractPrefix<Class>>,
    /// The exact tests, in canonical order.
    tests: BTreeSet<TestId>,
}

impl<Class: ClassTag> ContractSet<Class> {
    /// Builds one contract set.
    ///
    /// # Errors
    ///
    /// Returns an error when the set is empty, holds more than
    /// [`MAX_CONTRACT_TESTS`] tests, holds a test that does not lie
    /// below the prefix, or carries a prefix outside the target's own
    /// source module.
    #[inline]
    pub fn new(
        target: FunctionKey,
        prefix: ContractPrefix<Class>,
        tests: Vec<TestId>,
    ) -> Result<Self, Error> {
        Self::union(target, vec![prefix], tests)
    }

    /// Builds one contract set scoped by several prefixes, which is
    /// what a private target's public-contract scope needs
    /// (ARCHITECTURE Section 8.3).
    ///
    /// # Errors
    ///
    /// Returns an error when the prefix set is empty, the test set is
    /// empty or holds more than [`MAX_CONTRACT_TESTS`] tests, a test
    /// lies below no prefix, or a prefix names a module other than the
    /// target's own source module.
    #[inline]
    pub fn union(
        target: FunctionKey,
        prefixes: Vec<ContractPrefix<Class>>,
        tests: Vec<TestId>,
    ) -> Result<Self, Error> {
        for prefix in &prefixes {
            if *prefix.module_path() != target.module_path {
                return Err(Error::ForeignModule {
                    target_module: target.module_path.to_string(),
                    prefix_module: prefix.module_path().to_string(),
                });
            }
        }
        let scope: BTreeSet<ContractPrefix<Class>> = prefixes.into_iter().collect();
        if scope.is_empty() {
            return Err(Error::Empty {
                domain: "contract scope",
            });
        }
        if tests.len() > MAX_CONTRACT_TESTS {
            return Err(Error::TooLong {
                domain: "contract set size",
                limit: MAX_CONTRACT_TESTS,
                length: tests.len(),
            });
        }
        for test in &tests {
            if !scope.iter().any(|prefix| prefix.covers(&test.name)) {
                return Err(Error::OutsidePrefix {
                    prefix: rendered_scope(&scope),
                    test: test.to_string(),
                });
            }
        }
        let ordered: BTreeSet<TestId> = tests.into_iter().collect();
        if ordered.is_empty() {
            return Err(Error::Empty {
                domain: "contract set",
            });
        }
        Ok(Self {
            target,
            prefixes: scope,
            tests: ordered,
        })
    }

    /// The target function this contract scopes.
    #[inline]
    #[must_use]
    pub const fn target(&self) -> &FunctionKey {
        &self.target
    }

    /// The rendered scope: every prefix the tests live below, in
    /// canonical order.
    #[inline]
    #[must_use]
    pub fn scope(&self) -> String {
        rendered_scope(&self.prefixes)
    }

    /// The frozen pre-generic-owner scope used by legacy evidence schemas.
    #[inline]
    #[must_use]
    pub(crate) fn legacy_scope(&self) -> String {
        let projected = self
            .prefixes
            .iter()
            .map(ContractPrefix::legacy_projection)
            .collect::<BTreeSet<_>>();
        rendered_scope(&projected)
    }

    /// Every module prefix the tests live below, in canonical order.
    #[inline]
    pub fn prefixes(&self) -> impl Iterator<Item = &ContractPrefix<Class>> {
        self.prefixes.iter()
    }

    /// The class this contract belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> TestClass {
        Class::CLASS
    }

    /// The exact tests, in canonical order.
    #[inline]
    pub fn tests(&self) -> impl Iterator<Item = &TestId> {
        self.tests.iter()
    }

    /// The number of selected tests, which the constructor proves is
    /// never zero.
    #[inline]
    #[must_use]
    pub fn count(&self) -> usize {
        self.tests.len()
    }
}

/// The rendered list of one contract scope's prefixes.
fn rendered_scope<Prefix>(scope: &BTreeSet<Prefix>) -> String
where
    Prefix: Ord + fmt::Display,
{
    scope
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<String>>()
        .join(", ")
}

/// Contract-identity tests grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use crate::model::contract::{
        BinaryKind, ClassTag, ContractPrefix, RunnerBinaryId, TestBinaryId, TestId, TestName,
    };
    use crate::model::function::{
        CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
        TargetName,
    };
    use core::fmt;

    /// Parses a module path the fixtures require to be valid.
    fn module_path(text: &str) -> ModulePath {
        ModulePath::parse(text).expect("the fixture module path must parse")
    }

    /// Parses a test name the fixtures require to be valid.
    fn test_name(text: &str) -> TestName {
        TestName::parse(text).expect("the fixture test name must parse")
    }

    /// The fixture test binary.
    fn binary() -> TestBinaryId {
        TestBinaryId {
            package: PackageName::parse("rust-test-isolator")
                .expect("the fixture package must parse"),
            target: TargetName::parse("rust-test-isolator").expect("the fixture target parses"),
            kind: BinaryKind::Library,
            runner_id: RunnerBinaryId::parse("rust-test-isolator")
                .expect("the fixture binary ID parses"),
        }
    }

    /// A test in the fixture binary.
    fn test(name: &str) -> TestId {
        TestId {
            binary: binary(),
            name: test_name(name),
        }
    }

    /// A function key in the given module.
    fn key(module: &str, name: &str) -> FunctionKey {
        FunctionKey {
            target: CargoTarget {
                package: PackageName::parse("rust-test-isolator")
                    .expect("the fixture package must parse"),
                name: TargetName::parse("rust-test-isolator").expect("the fixture target parses"),
                kind: TargetKind::Library,
            },
            module_path: module_path(module),
            owner: Owner::Free,
            name: Identifier::parse(name).expect("the fixture name must parse"),
        }
    }

    /// A contract prefix in the given module for the given contract.
    fn prefix<Class>(module: &str, contract: &str) -> ContractPrefix<Class>
    where
        Class: ClassTag,
    {
        ContractPrefix::new(
            module_path(module),
            Identifier::parse(contract).expect("the fixture contract must parse"),
        )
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

    mod error {
        mod from {
            mod function_error {
                use crate::model::contract::Error;
                use crate::model::function::Error as FunctionError;

                #[test]
                fn retains_each_underlying_identity_failure() {
                    let sources = [
                        FunctionError::Empty {
                            domain: "identifier",
                        },
                        FunctionError::TooLong {
                            domain: "identifier length",
                            limit: 255,
                            length: 256,
                        },
                        FunctionError::Malformed {
                            domain: "identifier",
                            detail: "space is not allowed".to_owned(),
                        },
                    ];

                    for source in sources {
                        assert_eq!(Error::from(source.clone()), Error::Identity { source });
                    }
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::contract::Error;
                    use crate::model::function::Error as FunctionError;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_an_underlying_identity_failure() {
                        assert_eq!(
                            Error::Identity {
                                source: FunctionError::Empty {
                                    domain: "identifier",
                                },
                            }
                            .to_string(),
                            "contract identity is malformed: identifier must not be empty"
                        );
                    }

                    #[test]
                    fn renders_an_empty_value() {
                        assert_eq!(
                            Error::Empty {
                                domain: "contract set",
                            }
                            .to_string(),
                            "contract set must not be empty"
                        );
                    }

                    #[test]
                    fn renders_a_value_above_its_bound() {
                        assert_eq!(
                            Error::TooLong {
                                domain: "contract set size",
                                limit: 4096,
                                length: 4097,
                            }
                            .to_string(),
                            "contract set size is 4097, above the limit of 4096"
                        );
                    }

                    #[test]
                    fn renders_a_value_outside_its_grammar() {
                        assert_eq!(
                            Error::Malformed {
                                domain: "runner binary ID",
                                detail: "character '/' is not allowed in a binary ID".to_owned(),
                            }
                            .to_string(),
                            "runner binary ID is malformed: character '/' is not allowed in a binary ID"
                        );
                    }

                    #[test]
                    fn renders_a_test_outside_the_contract_prefix() {
                        assert_eq!(
                            Error::OutsidePrefix {
                                prefix: "model::tests::try_new".to_owned(),
                                test: "model::tests::parse::rejects_empty".to_owned(),
                            }
                            .to_string(),
                            "test model::tests::parse::rejects_empty does not lie below \
                             the contract prefix model::tests::try_new"
                        );
                    }

                    #[test]
                    fn renders_a_prefix_in_a_foreign_module() {
                        assert_eq!(
                            Error::ForeignModule {
                                target_module: "model".to_owned(),
                                prefix_module: "other".to_owned(),
                            }
                            .to_string(),
                            "a contract in module other cannot scope a target in module model"
                        );
                    }

                    #[test]
                    fn propagates_a_writer_refusal_for_every_variant() {
                        let refusals = [
                            Error::Identity {
                                source: FunctionError::Empty {
                                    domain: "identifier",
                                },
                            },
                            Error::Empty {
                                domain: "contract set",
                            },
                            Error::TooLong {
                                domain: "contract set size",
                                limit: 4,
                                length: 5,
                            },
                            Error::Malformed {
                                domain: "runner binary ID",
                                detail: "space".to_owned(),
                            },
                            Error::OutsidePrefix {
                                prefix: "model::tests::parse".to_owned(),
                                test: "other::case".to_owned(),
                            },
                            Error::ForeignModule {
                                target_module: "model".to_owned(),
                                prefix_module: "other".to_owned(),
                            },
                        ];

                        for refusal in refusals {
                            let mut sink = RefusingWriter { accepted: 0 };
                            assert_eq!(write!(sink, "{refusal}"), Err(fmt::Error));
                        }
                    }
                }
            }
        }

        #[expect(
            clippy::module_inception,
            reason = "the contract path mirrors the exact Rust source identity"
        )]
        mod error {
            #[expect(
                clippy::module_inception,
                reason = "the contract path mirrors the exact Rust source identity"
            )]
            mod error {
                mod source {
                    use crate::model::contract::Error;
                    use crate::model::function::Error as FunctionError;
                    use core::error::Error as _;

                    #[test]
                    fn reports_the_underlying_identity_failure() {
                        let refusal = Error::Identity {
                            source: FunctionError::Empty {
                                domain: "identifier",
                            },
                        };
                        assert_eq!(
                            refusal.source().map(ToString::to_string),
                            Some("identifier must not be empty".to_owned())
                        );
                    }

                    #[test]
                    fn reports_no_source_for_a_refusal_of_its_own() {
                        let refusals = [
                            Error::Empty {
                                domain: "contract set",
                            },
                            Error::TooLong {
                                domain: "contract set size",
                                limit: 4096,
                                length: 4097,
                            },
                            Error::Malformed {
                                domain: "runner binary ID",
                                detail: "character '/' is not allowed in a binary ID".to_owned(),
                            },
                            Error::OutsidePrefix {
                                prefix: "model::tests::try_new".to_owned(),
                                test: "model::tests::parse::rejects_empty".to_owned(),
                            },
                            Error::ForeignModule {
                                target_module: "model".to_owned(),
                                prefix_module: "other".to_owned(),
                            },
                        ];
                        assert!(refusals.iter().all(|refusal| refusal.source().is_none()));
                    }
                }
            }
        }
    }

    mod test_class {
        mod module_name {
            use crate::model::contract::TestClass;

            #[test]
            fn names_both_class_modules() {
                assert_eq!(TestClass::Unit.module_name(), "tests");
                assert_eq!(TestClass::Property.module_name(), "proptests");
            }
        }

        mod name {
            use crate::model::contract::TestClass;

            #[test]
            fn names_both_test_classes() {
                assert_eq!(TestClass::Unit.name(), "unit");
                assert_eq!(TestClass::Property.name(), "property");
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::contract::TestClass;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_every_class_as_its_name() {
                        assert_eq!(
                            [TestClass::Unit, TestClass::Property].map(|class| class.to_string()),
                            ["unit".to_owned(), "property".to_owned()]
                        );
                    }

                    #[test]
                    fn propagates_a_writer_refusal() {
                        for class in [TestClass::Unit, TestClass::Property] {
                            let mut sink = RefusingWriter { accepted: 0 };
                            assert_eq!(write!(sink, "{class}"), Err(fmt::Error));
                        }
                    }
                }
            }
        }
    }

    mod binary_kind {
        /// The `BinaryKind::name` contract.
        mod name {
            use crate::model::contract::BinaryKind;

            #[test]
            fn names_every_binary_kind() {
                assert_eq!(
                    [BinaryKind::Library, BinaryKind::Binary, BinaryKind::Test]
                        .map(BinaryKind::name),
                    ["lib", "bin", "test"]
                );
            }
        }
    }

    mod runner_binary_id {
        /// The `RunnerBinaryId::parse` contract.
        mod parse {
            use crate::model::contract::{Error, MAX_BINARY_ID_BYTES, RunnerBinaryId};

            #[test]
            fn accepts_a_separated_identifier() {
                let id = RunnerBinaryId::parse("rust-test-isolator::bin_main")
                    .expect("a separated ID must parse");
                assert_eq!(id.text(), "rust-test-isolator::bin_main");
            }

            #[test]
            fn renders_back_to_the_parsed_text() {
                let id =
                    RunnerBinaryId::parse("rust-test-isolator").expect("the fixture ID parses");
                assert_eq!(id.to_string(), "rust-test-isolator");
            }

            #[test]
            fn accepts_the_longest_identifier() {
                let longest = "a".repeat(MAX_BINARY_ID_BYTES);
                let id = RunnerBinaryId::parse(&longest).expect("the longest ID must parse");
                assert_eq!(id.text(), longest);
            }

            #[test]
            fn rejects_one_byte_past_the_longest_identifier() {
                let length = MAX_BINARY_ID_BYTES.wrapping_add(1);
                assert_eq!(
                    RunnerBinaryId::parse(&"a".repeat(length)),
                    Err(Error::TooLong {
                        domain: "runner binary ID length",
                        limit: MAX_BINARY_ID_BYTES,
                        length,
                    })
                );
            }

            #[test]
            fn rejects_an_empty_identifier() {
                assert_eq!(
                    RunnerBinaryId::parse(""),
                    Err(Error::Empty {
                        domain: "runner binary ID"
                    })
                );
            }

            #[test]
            fn rejects_a_character_outside_the_grammar() {
                assert_eq!(
                    RunnerBinaryId::parse("rust test isolator"),
                    Err(Error::Malformed {
                        domain: "runner binary ID",
                        detail: "character ' ' is not allowed in a binary ID".to_owned(),
                    })
                );
            }
        }

        mod text {
            use crate::model::contract::RunnerBinaryId;

            #[test]
            fn returns_the_exact_runner_owned_spelling() {
                let spelling = "package::target/path-01_A";
                let id = RunnerBinaryId::parse(spelling).expect("runner ID must parse");

                assert_eq!(id.text(), spelling);
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::contract::RunnerBinaryId;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_the_exact_runner_spelling() {
                        for spelling in ["runner", "package::target/path-01_A"] {
                            let id = RunnerBinaryId::parse(spelling).expect("runner ID must parse");
                            assert_eq!(id.to_string(), spelling);
                        }
                    }

                    #[test]
                    fn propagates_a_writer_refusal() {
                        let id =
                            RunnerBinaryId::parse("package::target").expect("runner ID must parse");
                        let mut sink = RefusingWriter { accepted: 0 };

                        assert_eq!(write!(sink, "{id}"), Err(fmt::Error));
                    }
                }
            }
        }
    }

    mod test_binary_id {
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::{RefusingWriter, binary};
                    use crate::model::contract::{BinaryKind, RunnerBinaryId};
                    use crate::model::function::{PackageName, TargetName};
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_only_the_runner_owned_id() {
                        let mut id = binary();
                        id.package = PackageName::parse("different-package")
                            .expect("the package name must parse");
                        id.target = TargetName::parse("different-target")
                            .expect("the target name must parse");
                        id.kind = BinaryKind::Test;
                        id.runner_id = RunnerBinaryId::parse("runner::bin/path-01")
                            .expect("the runner ID must parse");

                        assert_eq!(id.to_string(), "runner::bin/path-01");
                    }

                    #[test]
                    fn propagates_a_writer_refusal() {
                        let mut sink = RefusingWriter { accepted: 0 };

                        assert_eq!(write!(sink, "{}", binary()), Err(fmt::Error));
                    }
                }
            }
        }
    }

    mod test_id {
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::{RefusingWriter, test};
                    use crate::model::contract::RunnerBinaryId;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_binary_and_qualified_test_name() {
                        let mut id = test("tests::run::works");
                        id.binary.runner_id = RunnerBinaryId::parse("runner/bin-01")
                            .expect("the runner ID must parse");

                        assert_eq!(id.to_string(), "runner/bin-01::tests::run::works");
                    }

                    #[test]
                    fn propagates_a_writer_refusal() {
                        let id = test("tests::run::works");
                        for accepted in [0, 1] {
                            let mut sink = RefusingWriter { accepted };
                            assert_eq!(write!(sink, "{id}"), Err(fmt::Error));
                        }
                    }
                }
            }
        }
    }

    /// Owner-qualified `ContractPrefix` contracts.
    mod contract_prefix {
        mod module_path {
            use super::super::{module_path, prefix};
            use crate::model::contract::Unit;

            #[test]
            fn returns_the_exact_source_module_at_root_and_nested_depth() {
                let root = prefix::<Unit>("", "verify");
                let nested = prefix::<Unit>("model::contract", "verify");
                assert_eq!(root.module_path(), &module_path(""));
                assert_eq!(nested.module_path(), &module_path("model::contract"));
            }
        }

        mod contract {
            use super::super::prefix;
            use crate::model::contract::Unit;

            #[test]
            fn reports_the_public_contract_name() {
                assert_eq!(
                    prefix::<Unit>("model", "try_new").contract().text(),
                    "try_new"
                );
            }
        }

        mod class {
            use super::super::prefix;
            use crate::model::contract::{Property, TestClass, Unit};

            #[test]
            fn reports_the_class_its_marker_names() {
                assert_eq!(
                    [
                        prefix::<Unit>("model", "try_new").class(),
                        prefix::<Property>("model", "try_new").class(),
                    ],
                    [TestClass::Unit, TestClass::Property]
                );
            }
        }

        /// The `ContractPrefix::new` contract.
        mod new {
            use super::super::{module_path, test_name};
            use crate::model::contract::{ContractPrefix, Unit};
            use crate::model::function::Identifier;

            #[test]
            fn builds_a_free_function_namespace_with_one_test_leaf() {
                let prefix = ContractPrefix::<Unit>::new(
                    module_path("model"),
                    Identifier::parse("parse").expect("the function name must parse"),
                );

                let covered = prefix.covers(&test_name("model::tests::parse::round_trips"));

                assert!(covered);
            }
        }

        /// The `ContractPrefix::for_function` contract.
        mod for_function {
            use super::super::{key, module_path};
            use crate::model::contract::{
                ContractPrefix, Error, MAX_NAME_COMPONENTS, Property, Unit,
            };
            use crate::model::function::{
                Error as FunctionError, FunctionKey, Owner, TraitPath, TypePath,
            };

            fn trait_carrier_function(carrier_depth: usize) -> FunctionKey {
                let carrier = vec!["Carrier"; carrier_depth].join("::");
                let mut function = key("", "try_from");
                function.owner = Owner::Trait {
                    trait_path: TraitPath::parse(&format!("TryFrom<{carrier}>"))
                        .expect("the bounded top-level carrier path must parse"),
                    type_path: TypePath::parse("Workflow")
                        .expect("the implementing type path must parse"),
                };
                function
            }

            #[test]
            fn projects_inherent_and_trait_owner_paths() {
                let free = key("", "render");
                let mut inherent = key("", "new");
                inherent.owner = Owner::Inherent {
                    type_path: TypePath::parse("RunId").expect("the type path must parse"),
                };
                let mut trait_method = key("", "fmt");
                trait_method.owner = Owner::Trait {
                    trait_path: TraitPath::parse("fmt::Display")
                        .expect("the trait path must parse"),
                    type_path: TypePath::parse("URL").expect("the type path must parse"),
                };
                let mut numeric = key("", "parse");
                numeric.owner = Owner::Inherent {
                    type_path: TypePath::parse("IPv6Addr").expect("the type path must parse"),
                };
                let mut underscored = key("", "parse");
                underscored.owner = Owner::Inherent {
                    type_path: TypePath::parse("A_B").expect("the type path must parse"),
                };

                let observed =
                    [free, inherent, trait_method, numeric, underscored].map(|function| {
                        ContractPrefix::<Unit>::for_function(&function)
                            .expect("the owner must project")
                            .to_string()
                    });

                assert_eq!(
                    observed,
                    [
                        "tests::render",
                        "tests::run_id::new",
                        "tests::url::fmt::display::fmt",
                        "tests::i_pv6_addr::parse",
                        "tests::a_b::parse",
                    ]
                );
            }

            #[test]
            fn projects_generic_trait_carriers_after_the_contract_method() {
                let mut function = key("adapters::coverage", "from");
                function.owner = Owner::Trait {
                    trait_path: TraitPath::parse("From<process::Error>")
                        .expect("the generic trait path must parse"),
                    type_path: TypePath::parse("Error").expect("the type path must parse"),
                };

                let prefix = ContractPrefix::<Unit>::for_function(&function)
                    .expect("the generic trait owner must project");

                assert_eq!(
                    prefix.to_string(),
                    "adapters::coverage::tests::error::from::process::error"
                );
            }

            #[test]
            fn projects_nested_generic_trait_owners_by_top_level_carrier() {
                let cases = [
                    (
                        "TryFrom<Dag<NestedWorkflow<T>>>",
                        "workflow::tests::workflow::try_from::dag",
                    ),
                    (
                        "TryFrom<RawWorkflow<T>>",
                        "workflow::tests::workflow::try_from::raw_workflow",
                    ),
                ];

                for (trait_path, expected) in cases {
                    let mut function = key("workflow", "try_from");
                    function.owner = Owner::Trait {
                        trait_path: TraitPath::parse(trait_path)
                            .expect("the nested trait path must parse"),
                        type_path: TypePath::parse("Workflow")
                            .expect("the implementing type path must parse"),
                    };

                    let unit = ContractPrefix::<Unit>::for_function(&function)
                        .expect("the nested generic unit owner must project");
                    let property = ContractPrefix::<Property>::for_function(&function)
                        .expect("the nested generic property owner must project");
                    let expected_property = expected.replacen("::tests::", "::proptests::", 1);

                    assert_eq!(unit.to_string(), expected);
                    assert_eq!(property.to_string(), expected_property);
                }
            }

            #[test]
            fn rejects_a_snake_case_owner_above_the_identifier_bound() {
                let owner = format!("{}a", "aA".repeat(127));
                let mut function = key("", "parse");
                function.owner = Owner::Inherent {
                    type_path: TypePath::parse(&owner).expect("the source type path must parse"),
                };

                let error = ContractPrefix::<Unit>::for_function(&function)
                    .expect_err("the expanded owner must refuse");

                assert!(matches!(
                    error,
                    Error::Identity {
                        source: FunctionError::TooLong {
                            domain: "identifier length",
                            ..
                        }
                    }
                ));
            }

            #[test]
            fn rejects_a_trait_component_above_the_identifier_bound() {
                let owner = format!("{}a", "aA".repeat(127));
                let mut function = key("", "parse");
                function.owner = Owner::Trait {
                    trait_path: TraitPath::parse(&owner).expect("the source trait must parse"),
                    type_path: TypePath::parse("Url").expect("the source type must parse"),
                };

                let error = ContractPrefix::<Unit>::for_function(&function)
                    .expect_err("the expanded trait must refuse");

                assert!(matches!(error, Error::Identity { .. }));
            }

            #[test]
            fn rejects_a_trait_implementing_type_above_the_identifier_bound() {
                let owner = format!("{}a", "aA".repeat(127));
                let mut function = key("", "from");
                function.owner = Owner::Trait {
                    trait_path: TraitPath::parse("From").expect("the source trait must parse"),
                    type_path: TypePath::parse(&owner).expect("the source type must parse"),
                };

                let error = ContractPrefix::<Unit>::for_function(&function)
                    .expect_err("the expanded implementing type must refuse");

                assert!(matches!(error, Error::Identity { .. }));
            }

            #[test]
            fn rejects_a_trait_carrier_above_the_identifier_bound() {
                let carrier = format!("{}a", "aA".repeat(127));
                let mut function = key("", "from");
                function.owner = Owner::Trait {
                    trait_path: TraitPath::parse(&format!("From<{carrier}>"))
                        .expect("the source trait must parse"),
                    type_path: TypePath::parse("Error").expect("the source type must parse"),
                };

                let error = ContractPrefix::<Unit>::for_function(&function)
                    .expect_err("the expanded trait carrier must refuse");

                assert!(matches!(error, Error::Identity { .. }));
            }

            #[test]
            fn accepts_the_deepest_trait_carrier_that_leaves_one_test_leaf() {
                let carrier_depth = MAX_NAME_COMPONENTS.wrapping_sub(4);
                let function = trait_carrier_function(carrier_depth);

                let prefix = ContractPrefix::<Unit>::for_function(&function)
                    .expect("the carrier that leaves one test leaf must project");

                assert_eq!(
                    prefix.to_string().split("::").count(),
                    MAX_NAME_COMPONENTS.wrapping_sub(1)
                );
            }

            #[test]
            fn rejects_the_first_trait_carrier_that_leaves_no_test_leaf() {
                let carrier_depth = MAX_NAME_COMPONENTS.wrapping_sub(3);
                let function = trait_carrier_function(carrier_depth);

                let error = ContractPrefix::<Unit>::for_function(&function)
                    .expect_err("the carrier that leaves no test leaf must refuse");

                assert_eq!(
                    error,
                    Error::TooLong {
                        domain: "projected test name depth",
                        limit: MAX_NAME_COMPONENTS,
                        length: MAX_NAME_COMPONENTS.wrapping_add(1),
                    }
                );
            }

            #[test]
            fn rejects_a_namespace_that_leaves_no_test_leaf() {
                let mut boundary = key("", "parse");
                boundary.module_path = module_path(&vec!["m"; 29].join("::"));
                let mut function = key("", "parse");
                function.module_path = module_path(&vec!["m"; 30].join("::"));

                let boundary_prefix = ContractPrefix::<Unit>::for_function(&boundary)
                    .expect("the exact maximum-depth namespace must project");
                let error = ContractPrefix::<Unit>::for_function(&function)
                    .expect_err("the overdeep namespace must refuse");

                assert_eq!(
                    boundary_prefix.to_string().split("::").count(),
                    MAX_NAME_COMPONENTS.wrapping_sub(1)
                );
                assert_eq!(
                    error,
                    Error::TooLong {
                        domain: "projected test name depth",
                        limit: MAX_NAME_COMPONENTS,
                        length: 33,
                    }
                );
            }
        }

        /// The `ContractPrefix::for_class` contract.
        mod for_class {
            use super::super::prefix;
            use crate::model::contract::{Property, Unit};

            #[test]
            fn preserves_the_namespace_while_changing_the_class() {
                let unit = prefix::<Unit>("model", "parse");

                let property = unit.for_class::<Property>();

                assert_eq!(property.to_string(), "model::proptests::parse");
            }
        }

        /// The `ContractPrefix::is_prefix_of` contract.
        mod is_prefix_of {
            use super::super::{key, prefix};
            use crate::model::contract::{ContractPrefix, Unit};
            use crate::model::function::{Owner, TypePath};

            #[test]
            fn distinguishes_equal_ancestor_sibling_and_foreign_namespaces() {
                let ancestor = prefix::<Unit>("model", "url");
                let mut method = key("model", "parse");
                method.owner = Owner::Inherent {
                    type_path: TypePath::parse("Url").expect("the owner must parse"),
                };
                let descendant =
                    ContractPrefix::<Unit>::for_function(&method).expect("the method must project");
                let sibling = prefix::<Unit>("model", "other");
                let foreign = prefix::<Unit>("other", "url");

                let observed = [
                    ancestor.is_prefix_of(&ancestor),
                    ancestor.is_prefix_of(&descendant),
                    descendant.is_prefix_of(&ancestor),
                    ancestor.is_prefix_of(&sibling),
                    ancestor.is_prefix_of(&foreign),
                ];

                assert_eq!(observed, [true, true, false, false, false]);
            }
        }

        /// The `ContractPrefix::covers` contract.
        mod covers {
            use super::super::{key, prefix, test_name};
            use crate::model::contract::{ContractPrefix, Property, Unit};
            use crate::model::function::{Owner, TraitPath, TypePath};

            #[test]
            fn accepts_only_one_exact_leaf_below_the_structured_prefix() {
                let free = prefix::<Unit>("model", "parse");
                let mut function = key("model", "parse");
                function.owner = Owner::Inherent {
                    type_path: TypePath::parse("RunId").expect("the owner must parse"),
                };
                let owned = ContractPrefix::<Unit>::for_function(&function)
                    .expect("the owner must project");
                let mut generic_function = key("model", "try_from");
                generic_function.owner = Owner::Trait {
                    trait_path: TraitPath::parse("TryFrom<raw::RawWorkflow<T>>")
                        .expect("the trait path must parse"),
                    type_path: TypePath::parse("Workflow")
                        .expect("the implementing type must parse"),
                };
                let generic = ContractPrefix::<Unit>::for_function(&generic_function)
                    .expect("the generic owner must project");

                let observed = [
                    free.covers(&test_name("model::tests::parse::round_trips")),
                    free.covers(&test_name("other::tests::parse::round_trips")),
                    free.covers(&test_name("model::proptests::parse::round_trips")),
                    free.covers(&test_name("model::tests::other::round_trips")),
                    free.covers(&test_name("model::tests::parse")),
                    free.covers(&test_name("model::tests::parse::nested::round_trips")),
                    owned.covers(&test_name("model::tests::other::parse::round_trips")),
                    owned.covers(&test_name("model::tests::run_id::parse::round_trips")),
                    generic.covers(&test_name(
                        "model::tests::workflow::try_from::raw::raw_workflow::round_trips",
                    )),
                    generic.covers(&test_name(
                        "model::tests::workflow::try_from::other::round_trips",
                    )),
                    free.for_class::<Property>()
                        .covers(&test_name("model::proptests::parse::round_trips")),
                ];

                assert_eq!(
                    observed,
                    [
                        true, false, false, false, false, false, false, true, true, false, true,
                    ]
                );
            }
        }

        /// The owner-qualified `Display::fmt` contract.
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::{RefusingWriter, key, prefix};
                    use crate::model::contract::{ContractPrefix, Unit};
                    use crate::model::function::{Owner, TraitPath, TypePath};
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_every_component_and_propagates_each_write_refusal() {
                        let mut function = key("model", "fmt");
                        function.owner = Owner::Trait {
                            trait_path: TraitPath::parse("fmt::Display")
                                .expect("the trait path must parse"),
                            type_path: TypePath::parse("RunId").expect("the type path must parse"),
                        };
                        let owned = ContractPrefix::<Unit>::for_function(&function)
                            .expect("the owner must project");
                        let mut generic_function = key("model", "from");
                        generic_function.owner = Owner::Trait {
                            trait_path: TraitPath::parse("From<process::Error>")
                                .expect("the generic trait path must parse"),
                            type_path: TypePath::parse("Error")
                                .expect("the implementing type must parse"),
                        };
                        let generic = ContractPrefix::<Unit>::for_function(&generic_function)
                            .expect("the generic owner must project");
                        let root = prefix::<Unit>("", "parse");

                        let rendered = owned.to_string();
                        let mut has_failure = false;
                        for accepted in 0..=6 {
                            let mut sink = RefusingWriter { accepted };
                            has_failure |= write!(sink, "{owned}") == Err(fmt::Error);
                        }
                        let mut generic_has_failure = false;
                        for accepted in 0..=12 {
                            let mut sink = RefusingWriter { accepted };
                            generic_has_failure |= write!(sink, "{generic}") == Err(fmt::Error);
                        }
                        let mut root_sink = RefusingWriter { accepted: 0 };

                        assert_eq!(rendered, "model::tests::run_id::fmt::display::fmt");
                        assert_eq!(
                            generic.to_string(),
                            "model::tests::error::from::process::error"
                        );
                        assert!(has_failure);
                        assert!(generic_has_failure);
                        assert_eq!(write!(root_sink, "{root}"), Err(fmt::Error));
                    }
                }
            }
        }

        /// The private `ContractPrefix::legacy_projection` carrier boundary.
        mod legacy_projection {
            use super::super::key;
            use crate::model::contract::{ContractPrefix, Unit};
            use crate::model::function::{Owner, TraitPath, TypePath};

            #[test]
            fn projects_the_frozen_owner_without_the_current_suffix() {
                let mut function = key("", "from");
                function.owner = Owner::Trait {
                    trait_path: TraitPath::parse("From<Alpha>")
                        .expect("the generic trait path must parse"),
                    type_path: TypePath::parse("Error")
                        .expect("the implementing type path must parse"),
                };
                let current = ContractPrefix::<Unit>::for_function(&function)
                    .expect("the current prefix must project");

                let projected = current.legacy_projection();

                assert_eq!(projected.to_string(), "tests::error::from::from");
            }
        }
    }

    mod test_name {
        mod components {
            use crate::model::contract::TestName;
            use crate::model::function::Identifier;

            #[test]
            fn returns_the_only_component_of_a_bare_name() {
                let name = TestName::parse("smoke").expect("the bare name must parse");

                assert_eq!(
                    name.components().map(Identifier::text).collect::<Vec<_>>(),
                    ["smoke"]
                );
            }

            #[test]
            fn returns_every_qualified_component_in_order() {
                let name = TestName::parse("tests::try_new::rejects_empty")
                    .expect("the qualified name must parse");

                assert_eq!(
                    name.components().map(Identifier::text).collect::<Vec<_>>(),
                    ["tests", "try_new", "rejects_empty"]
                );
            }
        }

        /// The `TestName::parse` contract.
        mod parse {
            use crate::model::contract::{Error, MAX_NAME_COMPONENTS, TestName};
            use crate::model::function::Error as FunctionError;

            #[test]
            fn parses_a_qualified_name_and_renders_it_back() {
                let parsed = TestName::parse("tests::try_new::rejects_empty")
                    .expect("a qualified name parses");
                assert_eq!(parsed.to_string(), "tests::try_new::rejects_empty");
            }

            #[test]
            fn parses_a_single_component_name() {
                let parsed = TestName::parse("smoke").expect("a bare name parses");
                assert_eq!(parsed.to_string(), "smoke");
            }

            #[test]
            fn rejects_an_empty_name() {
                assert_eq!(
                    TestName::parse(""),
                    Err(Error::Identity {
                        source: FunctionError::Empty {
                            domain: "identifier"
                        }
                    })
                );
            }

            #[test]
            fn rejects_a_filterset_metacharacter() {
                assert_eq!(
                    TestName::parse("tests::try_new(1)"),
                    Err(Error::Identity {
                        source: FunctionError::Malformed {
                            domain: "identifier",
                            detail: "character '(' is not allowed in an identifier".to_owned(),
                        }
                    })
                );
            }

            #[test]
            fn rejects_embedded_whitespace() {
                assert_eq!(
                    TestName::parse("tests::try new"),
                    Err(Error::Identity {
                        source: FunctionError::Malformed {
                            domain: "identifier",
                            detail: "character ' ' is not allowed in an identifier".to_owned(),
                        }
                    })
                );
            }

            #[test]
            fn accepts_the_deepest_name() {
                let deepest = vec!["a"; MAX_NAME_COMPONENTS].join("::");
                let parsed = TestName::parse(&deepest).expect("the bound parses");
                assert_eq!(parsed.components().count(), MAX_NAME_COMPONENTS);
            }

            #[test]
            fn rejects_one_component_past_the_deepest_name() {
                let length = MAX_NAME_COMPONENTS.wrapping_add(1);
                assert_eq!(
                    TestName::parse(&vec!["a"; length].join("::")),
                    Err(Error::TooLong {
                        domain: "test name depth",
                        limit: MAX_NAME_COMPONENTS,
                        length,
                    })
                );
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::{RefusingWriter, test_name};
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_bare_and_qualified_names() {
                        assert_eq!(test_name("smoke").to_string(), "smoke");
                        assert_eq!(
                            test_name("tests::try_new::rejects_empty").to_string(),
                            "tests::try_new::rejects_empty"
                        );
                    }

                    #[test]
                    fn refuses_to_render_past_a_refused_head_write() {
                        let name = test_name("tests::try_new::rejects_empty");
                        let mut sink = RefusingWriter { accepted: 0 };
                        assert_eq!(write!(sink, "{name}"), Err(fmt::Error));
                    }

                    #[test]
                    fn refuses_to_render_past_a_refused_tail_write() {
                        let name = test_name("tests::try_new::rejects_empty");
                        let mut sink = RefusingWriter { accepted: 1 };
                        assert_eq!(write!(sink, "{name}"), Err(fmt::Error));
                    }
                }
            }
        }
    }

    /// The `ContractPrefix::covers` contract.
    mod contract_prefix_covers {
        use super::{prefix, test_name};
        use crate::model::contract::{Property, Unit};

        #[test]
        fn covers_a_case_below_the_contract_module() {
            let scope = prefix::<Unit>("model", "try_new");
            assert!(scope.covers(&test_name("model::tests::try_new::rejects_empty")));
        }

        #[test]
        fn does_not_cover_a_case_nested_below_the_test_name() {
            let scope = prefix::<Unit>("model", "try_new");
            assert!(
                !scope.covers(&test_name("model::tests::try_new::bounds::rejects_zero")),
                "one contract owns exactly one test-name leaf"
            );
        }

        #[test]
        fn covers_a_root_module_contract() {
            let scope = prefix::<Unit>("", "try_new");
            assert!(scope.covers(&test_name("tests::try_new::rejects_empty")));
        }

        #[test]
        fn does_not_cover_the_bare_contract_module() {
            let scope = prefix::<Unit>("model", "try_new");
            assert!(!scope.covers(&test_name("model::tests::try_new")));
        }

        #[test]
        fn does_not_cover_the_other_class_module() {
            let scope = prefix::<Unit>("model", "try_new");
            assert!(!scope.covers(&test_name("model::proptests::try_new::round_trips")));
        }

        #[test]
        fn the_property_marker_covers_the_property_module() {
            let scope = prefix::<Property>("model", "try_new");
            assert!(scope.covers(&test_name("model::proptests::try_new::round_trips")));
        }

        #[test]
        fn does_not_cover_another_contract() {
            let scope = prefix::<Unit>("model", "try_new");
            assert!(!scope.covers(&test_name("model::tests::parse::rejects_empty")));
        }

        #[test]
        fn does_not_cover_another_module() {
            let scope = prefix::<Unit>("model", "try_new");
            assert!(!scope.covers(&test_name("other::tests::try_new::rejects_empty")));
        }

        #[test]
        fn does_not_cover_a_name_that_stops_at_the_class_module() {
            let scope = prefix::<Unit>("model", "try_new");
            assert!(!scope.covers(&test_name("model::tests")));
        }
    }

    /// The typed legacy-prefix projection and widening contracts.
    pub(super) mod legacy_contract_prefix {
        use super::{RefusingWriter, key};
        use crate::model::contract::{ContractPrefix, Unit};
        use crate::model::function::{Owner, TraitPath, TypePath};
        use core::fmt::{Error as FmtError, Write as _};

        pub(super) fn generic_prefix(argument: &str) -> ContractPrefix<Unit> {
            let mut function = key("", "from");
            function.owner = Owner::Trait {
                trait_path: TraitPath::parse(&format!("From<{argument}>"))
                    .expect("the generic trait path must parse"),
                type_path: TypePath::parse("Error").expect("the implementing type path must parse"),
            };
            ContractPrefix::for_function(&function).expect("the generic trait prefix must project")
        }

        pub(super) fn inherent_prefix(
            type_path: &str,
            function_name: &str,
        ) -> ContractPrefix<Unit> {
            let mut function = key("", function_name);
            function.owner = Owner::Inherent {
                type_path: TypePath::parse(type_path).expect("the inherent type path must parse"),
            };
            ContractPrefix::for_function(&function).expect("the inherent prefix must project")
        }

        /// The preflight-only structural ordering contract.
        pub(in crate::model::contract) mod structural_cmp {
            use crate::model::contract::LegacyContractPrefix;
            use std::collections::BTreeSet;
            use std::panic::panic_any;

            /// The exact rejected order produced by the Red accommodation.
            #[derive(Debug, PartialEq, Eq)]
            struct NonStructuralPreflightOrder {
                observed: Vec<String>,
            }

            /// The final assertion shared unchanged by the Red and Green
            /// comparator states.
            #[expect(
                clippy::panic,
                reason = "the retained Red catches and types only the exact derived-order mismatch"
            )]
            pub(in crate::model::contract) fn final_structural_order_assertion(
                argument: &str,
                interference: &str,
            ) {
                let mut prefixes = [
                    super::generic_prefix(argument).legacy_projection(),
                    super::inherent_prefix("Error::From", interference).legacy_projection(),
                    super::inherent_prefix("Error::From::From", "x").legacy_projection(),
                ];
                prefixes.sort_by(LegacyContractPrefix::structural_cmp);
                let observed = prefixes.map(|prefix| prefix.to_string()).to_vec();
                let expected = vec![
                    "tests::error::from::from".to_owned(),
                    "tests::error::from::from::x".to_owned(),
                    format!("tests::error::from::{interference}"),
                ];
                if observed != expected {
                    panic_any(NonStructuralPreflightOrder { observed });
                }
            }

            #[test]
            fn keeps_a_structural_descendant_adjacent_for_preflight() {
                final_structural_order_assertion("Alpha", "z");
            }

            #[test]
            fn preserves_frozen_wire_order_for_safe_siblings() {
                let interposed = super::inherent_prefix("Error::From", "z").legacy_projection();
                let nested = super::inherent_prefix("Error::From::Alpha", "x").legacy_projection();
                let wire_order = [interposed, nested]
                    .into_iter()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .map(|prefix| prefix.to_string())
                    .collect::<Vec<_>>();

                assert_eq!(
                    wire_order,
                    ["tests::error::from::z", "tests::error::from::alpha::x",]
                );
            }
        }

        #[test]
        fn projects_only_the_frozen_owner_and_contract_components() {
            let current = generic_prefix("Alpha");

            let projected = current.legacy_projection();

            assert_eq!(current.to_string(), "tests::error::from::alpha");
            assert_eq!(projected.to_string(), "tests::error::from::from");
        }

        #[test]
        fn refuses_each_fallible_legacy_prefix_write() {
            let mut nested_function = key("model", "from");
            nested_function.owner = Owner::Trait {
                trait_path: TraitPath::parse("From<Alpha>")
                    .expect("the generic trait path must parse"),
                type_path: TypePath::parse("Error").expect("the implementing type path must parse"),
            };
            let nested = ContractPrefix::<Unit>::for_function(&nested_function)
                .expect("the nested prefix must project")
                .legacy_projection();
            let root = generic_prefix("Alpha").legacy_projection();

            for (prefix, accepted) in [(&nested, 0), (&root, 0), (&root, 1)] {
                let mut sink = RefusingWriter { accepted };
                assert_eq!(write!(sink, "{prefix}"), Err(FmtError));
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::function::ModulePath;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_every_component_and_propagates_each_write_refusal() {
                        let root_current = super::super::super::generic_prefix("Alpha");
                        let root = root_current.legacy_projection();
                        let mut nested_current = root_current;
                        nested_current.module_path =
                            ModulePath::parse("model").expect("the nested module must parse");
                        let nested = nested_current.legacy_projection();

                        assert_eq!(root.to_string(), "tests::error::from::from");
                        assert_eq!(nested.to_string(), "model::tests::error::from::from");
                        for accepted in 0..5 {
                            let mut sink = RefusingWriter { accepted };
                            assert_eq!(write!(sink, "{nested}"), Err(fmt::Error));
                        }
                    }
                }
            }
        }
    }

    mod legacy_contract_prefix_widening {
        mod from_projected_order {
            use crate::model::contract::LegacyContractPrefixWidening;
            use crate::model::function::ModulePath;

            #[test]
            fn admits_only_an_ordered_same_module_strict_ancestor_pair() {
                let ancestor = super::super::legacy_contract_prefix::generic_prefix("Alpha");
                let descendant =
                    super::super::legacy_contract_prefix::inherent_prefix("Error::From::From", "x");
                let valid = LegacyContractPrefixWidening::from_projected_order(
                    ancestor.clone(),
                    descendant,
                );
                let equal = LegacyContractPrefixWidening::from_projected_order(
                    ancestor.clone(),
                    super::super::legacy_contract_prefix::generic_prefix("Beta"),
                );
                let sibling = LegacyContractPrefixWidening::from_projected_order(
                    ancestor.clone(),
                    super::super::legacy_contract_prefix::inherent_prefix("Error::Other", "x"),
                );
                let reverse = LegacyContractPrefixWidening::from_projected_order(
                    super::super::legacy_contract_prefix::inherent_prefix("Error::From::From", "x"),
                    ancestor.clone(),
                );
                let mut foreign_current = ancestor.clone();
                foreign_current.module_path =
                    ModulePath::parse("model").expect("the foreign module must parse");
                let foreign_proof =
                    LegacyContractPrefixWidening::from_projected_order(ancestor, foreign_current);

                assert!(valid.is_some());
                assert_eq!(
                    [equal, sibling, reverse, foreign_proof],
                    [None, None, None, None]
                );
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::contract::LegacyContractPrefixWidening;

                    #[test]
                    fn renders_only_values_derived_from_the_current_pair() {
                        let proof = LegacyContractPrefixWidening::from_projected_order(
                            super::super::super::super::legacy_contract_prefix::generic_prefix(
                                "Alpha",
                            ),
                            super::super::super::super::legacy_contract_prefix::inherent_prefix(
                                "Error::From::From",
                                "x",
                            ),
                        )
                        .expect("the projected pair must widen");

                        assert_eq!(
                            proof.to_string(),
                            "current unit contract prefixes tests::error::from::alpha and \
                             tests::error::from::from::x to strict ancestor \
                             tests::error::from::from and descendant \
                             tests::error::from::from::x"
                        );
                    }
                }
            }
        }
    }

    /// The `ContractPrefix` rendering contract.
    mod contract_prefix_display {
        use super::{key, prefix};
        use crate::model::contract::{ContractPrefix, Property, Unit};
        use crate::model::function::{Owner, TypePath};
        use core::fmt::{self, Write as _};

        #[test]
        fn renders_a_nested_unit_prefix() {
            assert_eq!(
                prefix::<Unit>("model", "try_new").to_string(),
                "model::tests::try_new"
            );
        }

        #[test]
        fn renders_a_nested_property_prefix() {
            assert_eq!(
                prefix::<Property>("model", "try_new").to_string(),
                "model::proptests::try_new"
            );
        }

        #[test]
        fn renders_a_root_prefix_without_a_leading_separator() {
            assert_eq!(prefix::<Unit>("", "try_new").to_string(), "tests::try_new");
        }

        #[test]
        fn refuses_to_render_past_a_refused_module_write() {
            let rendered = prefix::<Unit>("model", "try_new");
            let mut sink = super::RefusingWriter { accepted: 0 };
            assert_eq!(write!(sink, "{rendered}"), Err(fmt::Error));
        }

        #[test]
        fn refuses_to_render_past_a_refused_class_write() {
            let rendered = prefix::<Unit>("", "try_new");
            let mut sink = super::RefusingWriter { accepted: 0 };
            assert_eq!(write!(sink, "{rendered}"), Err(fmt::Error));
        }

        #[test]
        fn refuses_to_render_past_a_refused_owner_write() {
            let mut function = key("", "new");
            function.owner = Owner::Inherent {
                type_path: TypePath::parse("RunId").expect("the owner must parse"),
            };
            let rendered =
                ContractPrefix::<Unit>::for_function(&function).expect("the owner must project");
            let mut sink = super::RefusingWriter { accepted: 1 };
            assert_eq!(write!(sink, "{rendered}"), Err(fmt::Error));
        }
    }

    /// The `ContractSet::new` contract.
    mod contract_set_new {
        use super::{key, prefix, test};
        use crate::model::contract::{
            ContractSet, Error, MAX_CONTRACT_TESTS, TestClass, TestId, Unit,
        };

        #[test]
        fn reports_its_target_function() {
            let set = ContractSet::new(
                key("model", "try_new"),
                prefix::<Unit>("model", "try_new"),
                vec![test("model::tests::try_new::rejects_empty")],
            )
            .expect("one covered test builds a contract set");
            assert_eq!(set.target(), &key("model", "try_new"));
        }

        #[test]
        fn reports_its_class_from_the_marker() {
            let set = ContractSet::new(
                key("model", "try_new"),
                prefix::<Unit>("model", "try_new"),
                vec![test("model::tests::try_new::rejects_empty")],
            )
            .expect("one covered test builds a contract set");
            assert_eq!(set.class(), TestClass::Unit);
        }

        #[test]
        fn orders_tests_canonically_regardless_of_input_order() {
            let build = |tests: Vec<TestId>| {
                ContractSet::new(
                    key("model", "try_new"),
                    prefix::<Unit>("model", "try_new"),
                    tests,
                )
                .expect("covered tests build a contract set")
            };
            let forward = build(vec![
                test("model::tests::try_new::accepts_one"),
                test("model::tests::try_new::rejects_empty"),
            ]);
            let reversed = build(vec![
                test("model::tests::try_new::rejects_empty"),
                test("model::tests::try_new::accepts_one"),
            ]);
            assert_eq!(
                forward.tests().collect::<Vec<&TestId>>(),
                reversed.tests().collect::<Vec<&TestId>>()
            );
        }

        #[test]
        fn deduplicates_a_repeated_test() {
            let set = ContractSet::new(
                key("model", "try_new"),
                prefix::<Unit>("model", "try_new"),
                vec![
                    test("model::tests::try_new::rejects_empty"),
                    test("model::tests::try_new::rejects_empty"),
                ],
            )
            .expect("a repeated test deduplicates");
            assert_eq!(set.count(), 1);
        }

        #[test]
        fn rejects_an_empty_set() {
            assert_eq!(
                ContractSet::new(
                    key("model", "try_new"),
                    prefix::<Unit>("model", "try_new"),
                    Vec::new(),
                ),
                Err(Error::Empty {
                    domain: "contract set"
                })
            );
        }

        #[test]
        fn rejects_a_test_outside_the_prefix() {
            assert_eq!(
                ContractSet::new(
                    key("model", "try_new"),
                    prefix::<Unit>("model", "try_new"),
                    vec![test("model::tests::parse::rejects_empty")],
                ),
                Err(Error::OutsidePrefix {
                    prefix: "model::tests::try_new".to_owned(),
                    test: "rust-test-isolator::model::tests::parse::rejects_empty".to_owned(),
                })
            );
        }

        #[test]
        fn accepts_the_largest_contract_set() {
            let covered = test("model::tests::try_new::rejects_empty");
            let set = ContractSet::new(
                key("model", "try_new"),
                prefix::<Unit>("model", "try_new"),
                vec![covered; MAX_CONTRACT_TESTS],
            )
            .expect("the largest input builds a contract set");
            assert_eq!(set.count(), 1);
        }

        #[test]
        fn rejects_one_test_past_the_largest_contract_set() {
            let covered = test("model::tests::try_new::rejects_empty");
            let length = MAX_CONTRACT_TESTS.wrapping_add(1);
            assert_eq!(
                ContractSet::new(
                    key("model", "try_new"),
                    prefix::<Unit>("model", "try_new"),
                    vec![covered; length],
                ),
                Err(Error::TooLong {
                    domain: "contract set size",
                    limit: MAX_CONTRACT_TESTS,
                    length,
                })
            );
        }

        #[test]
        fn accepts_a_private_target_scoped_to_a_public_contract_in_its_module() {
            let set = ContractSet::new(
                key("model", "helper"),
                prefix::<Unit>("model", "try_new"),
                vec![test("model::tests::try_new::rejects_empty")],
            )
            .expect("a same-module public contract scopes a private target");
            assert_eq!(set.scope(), "model::tests::try_new");
        }
    }

    /// The `ContractSet` contracts added after construction.
    mod contract_set {
        mod union {
            use super::super::{key, prefix, test};
            use crate::model::contract::{ContractSet, Error, MAX_CONTRACT_TESTS, Unit};

            #[test]
            fn canonicalizes_multiple_prefixes_and_tests() {
                let alpha = prefix::<Unit>("model", "alpha");
                let zeta = prefix::<Unit>("model", "zeta");
                let alpha_test = test("model::tests::alpha::works");
                let zeta_test = test("model::tests::zeta::works");
                let set = ContractSet::union(
                    key("model", "private"),
                    vec![zeta.clone(), alpha.clone(), alpha.clone()],
                    vec![zeta_test.clone(), alpha_test.clone(), alpha_test.clone()],
                )
                .expect("the union must build");

                assert_eq!(set.prefixes().collect::<Vec<_>>(), vec![&alpha, &zeta]);
                assert_eq!(
                    set.tests().collect::<Vec<_>>(),
                    vec![&alpha_test, &zeta_test]
                );
            }

            #[test]
            fn rejects_an_empty_contract_scope() {
                assert_eq!(
                    ContractSet::<Unit>::union(
                        key("model", "private"),
                        Vec::new(),
                        vec![test("model::tests::alpha::works")],
                    ),
                    Err(Error::Empty {
                        domain: "contract scope"
                    })
                );
            }

            #[test]
            fn rejects_a_prefix_from_another_module() {
                assert_eq!(
                    ContractSet::union(
                        key("model", "private"),
                        vec![prefix::<Unit>("other", "alpha")],
                        vec![test("other::tests::alpha::works")],
                    ),
                    Err(Error::ForeignModule {
                        target_module: "model".to_owned(),
                        prefix_module: "other".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_input_past_the_test_limit() {
                let length = MAX_CONTRACT_TESTS.wrapping_add(1);
                assert_eq!(
                    ContractSet::union(
                        key("model", "private"),
                        vec![prefix::<Unit>("model", "alpha")],
                        vec![test("model::tests::alpha::works"); length],
                    ),
                    Err(Error::TooLong {
                        domain: "contract set size",
                        limit: MAX_CONTRACT_TESTS,
                        length,
                    })
                );
            }

            #[test]
            fn rejects_a_test_outside_every_prefix() {
                let outside = test("model::tests::zeta::works");
                assert_eq!(
                    ContractSet::union(
                        key("model", "private"),
                        vec![prefix::<Unit>("model", "alpha")],
                        vec![outside.clone()],
                    ),
                    Err(Error::OutsidePrefix {
                        prefix: "model::tests::alpha".to_owned(),
                        test: outside.to_string(),
                    })
                );
            }

            #[test]
            fn rejects_an_empty_test_set() {
                assert_eq!(
                    ContractSet::union(
                        key("model", "private"),
                        vec![prefix::<Unit>("model", "alpha")],
                        Vec::new(),
                    ),
                    Err(Error::Empty {
                        domain: "contract set"
                    })
                );
            }
        }

        mod new {
            use super::super::{key, prefix, test};
            use crate::model::contract::{ContractSet, Error, Unit};

            #[test]
            fn accepts_one_covered_test() {
                let set = ContractSet::new(
                    key("model", "try_new"),
                    prefix::<Unit>("model", "try_new"),
                    vec![test("model::tests::try_new::rejects_empty")],
                )
                .expect("one covered test builds a contract set");
                assert_eq!(set.count(), 1);
            }

            #[test]
            fn rejects_a_prefix_in_another_module() {
                assert_eq!(
                    ContractSet::new(
                        key("model", "try_new"),
                        prefix::<Unit>("other", "try_new"),
                        vec![test("other::tests::try_new::rejects_empty")],
                    ),
                    Err(Error::ForeignModule {
                        target_module: "model".to_owned(),
                        prefix_module: "other".to_owned(),
                    })
                );
            }
        }

        mod target {
            use super::super::{key, prefix, test};
            use crate::model::contract::{ContractSet, Unit};

            #[test]
            fn returns_the_owned_target_independently_of_its_contract_name() {
                let target = key("model", "helper");
                let set = ContractSet::new(
                    target.clone(),
                    prefix::<Unit>("model", "verify"),
                    vec![test("model::tests::verify::works")],
                )
                .expect("the scoped contract set must build");

                assert_eq!(set.target(), &target);
            }
        }

        mod scope {
            use super::super::{key, prefix, test};
            use crate::model::contract::{ContractSet, Unit};

            #[test]
            fn renders_distinct_prefixes_in_canonical_order() {
                let set = ContractSet::union(
                    key("model", "helper"),
                    vec![
                        prefix::<Unit>("model", "zeta"),
                        prefix::<Unit>("model", "alpha"),
                        prefix::<Unit>("model", "alpha"),
                    ],
                    vec![
                        test("model::tests::alpha::works"),
                        test("model::tests::zeta::works"),
                    ],
                )
                .expect("the scoped contract set must build");

                assert_eq!(set.scope(), "model::tests::alpha, model::tests::zeta");
            }
        }

        mod prefixes {
            use super::super::{key, prefix, test};
            use crate::model::contract::{ContractSet, Unit};

            #[test]
            fn returns_canonical_distinct_prefixes() {
                let alpha = prefix::<Unit>("model", "alpha");
                let zeta = prefix::<Unit>("model", "zeta");
                let set = ContractSet::union(
                    key("model", "helper"),
                    vec![zeta.clone(), alpha.clone(), alpha.clone()],
                    vec![
                        test("model::tests::alpha::works"),
                        test("model::tests::zeta::works"),
                    ],
                )
                .expect("the scoped contract set must build");

                assert_eq!(set.prefixes().collect::<Vec<_>>(), vec![&alpha, &zeta]);
            }
        }

        mod tests {
            use super::super::{key, prefix, test};
            use crate::model::contract::{ContractSet, Unit};

            #[test]
            fn returns_distinct_tests_in_canonical_order() {
                let alpha = test("model::tests::verify::alpha");
                let zeta = test("model::tests::verify::zeta");
                let set = ContractSet::new(
                    key("model", "verify"),
                    prefix::<Unit>("model", "verify"),
                    vec![zeta.clone(), alpha.clone(), alpha.clone()],
                )
                .expect("the non-empty contract set must build");

                assert_eq!(set.tests().collect::<Vec<_>>(), vec![&alpha, &zeta]);
            }
        }

        mod count {
            use super::super::{key, prefix, test};
            use crate::model::contract::{ContractSet, Unit};

            #[test]
            fn counts_distinct_selected_tests_after_duplicate_collapse() {
                let first = test("model::tests::verify::first");
                let second = test("model::tests::verify::second");
                let set = ContractSet::new(
                    key("model", "verify"),
                    prefix::<Unit>("model", "verify"),
                    vec![first.clone(), second, first],
                )
                .expect("the non-empty contract set must build");

                assert_eq!(set.count(), 2);
            }
        }

        mod class {
            use super::super::{key, prefix, test};
            use crate::model::contract::{ContractSet, Property, TestClass, Unit};

            #[test]
            fn reports_the_class_selected_by_the_type_parameter() {
                let unit = ContractSet::new(
                    key("model", "verify"),
                    prefix::<Unit>("model", "verify"),
                    vec![test("model::tests::verify::works")],
                )
                .expect("unit contract must build");
                let property = ContractSet::new(
                    key("model", "verify"),
                    prefix::<Property>("model", "verify"),
                    vec![test("model::proptests::verify::works")],
                )
                .expect("property contract must build");

                assert_eq!(unit.class(), TestClass::Unit);
                assert_eq!(property.class(), TestClass::Property);
            }
        }

        /// The `ContractSet::legacy_scope` contract.
        mod legacy_scope {
            use super::super::{key, test};
            use crate::model::contract::{ContractPrefix, ContractSet, Unit};
            use crate::model::function::{Owner, TraitPath, TypePath};

            #[test]
            fn canonicalizes_and_deduplicates_after_projecting_generic_arguments() {
                let generic_prefix = |argument: &str| {
                    let mut function = key("model", "from");
                    function.owner = Owner::Trait {
                        trait_path: TraitPath::parse(&format!("From<{argument}>"))
                            .expect("the generic trait path must parse"),
                        type_path: TypePath::parse("Error")
                            .expect("the implementing type path must parse"),
                    };
                    ContractPrefix::<Unit>::for_function(&function)
                        .expect("the generic owner must project")
                };
                let process = generic_prefix("process::Error");
                let selection = generic_prefix("selection::Error");
                let set = ContractSet::union(
                    key("model", "helper"),
                    vec![selection, process],
                    vec![
                        test("model::tests::error::from::process::error::works"),
                        test("model::tests::error::from::selection::error::works"),
                    ],
                )
                .expect("the current generic scopes must build");

                let observed = set.legacy_scope();

                assert_eq!(observed, "model::tests::error::from::from");
            }
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "generated values and fixed fixture identities must satisfy their constructors"
)]
mod proptests {
    use crate::model::contract::{ContractPrefix, Unit};
    use crate::model::function::{
        CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
        TargetName, TraitPath, TypePath,
    };
    use core::iter::once;

    mod error {
        mod from {
            mod function_error {
                use crate::model::contract::Error;
                use crate::model::function::Error as FunctionError;
                use proptest::prelude::*;

                proptest! {
                    #[test]
                    fn preserves_generated_identity_failures(
                        detail in "[a-zA-Z0-9 ]{0,16}",
                        limit in any::<usize>(),
                        length in any::<usize>(),
                    ) {
                        let sources = [
                            FunctionError::Malformed {
                                domain: "identifier",
                                detail,
                            },
                            FunctionError::TooLong {
                                domain: "identifier length",
                                limit,
                                length,
                            },
                        ];

                        for source in sources {
                            prop_assert_eq!(
                                Error::from(source.clone()),
                                Error::Identity { source },
                            );
                        }
                    }
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::contract::Error;
                    use crate::model::function::Error as FunctionError;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_every_generated_refusal_variant(
                            detail in "[a-zA-Z0-9 ]{0,16}",
                            prefix in "[a-z]{1,8}",
                            test in "[a-z]{1,8}",
                            target_module in "[a-z]{1,8}",
                            prefix_module in "[a-z]{1,8}",
                            limit in any::<usize>(),
                            length in any::<usize>(),
                        ) {
                            let cases = [
                                (
                                    Error::Identity {
                                        source: FunctionError::Malformed {
                                            domain: "identifier",
                                            detail: detail.clone(),
                                        },
                                    },
                                    format!(
                                        "contract identity is malformed: identifier is malformed: {detail}"
                                    ),
                                ),
                                (
                                    Error::Empty { domain: "contract set" },
                                    "contract set must not be empty".to_owned(),
                                ),
                                (
                                    Error::TooLong {
                                        domain: "contract set size",
                                        limit,
                                        length,
                                    },
                                    format!(
                                        "contract set size is {length}, above the limit of {limit}"
                                    ),
                                ),
                                (
                                    Error::Malformed {
                                        domain: "runner binary ID",
                                        detail: detail.clone(),
                                    },
                                    format!("runner binary ID is malformed: {detail}"),
                                ),
                                (
                                    Error::OutsidePrefix {
                                        prefix: prefix.clone(),
                                        test: test.clone(),
                                    },
                                    format!(
                                        "test {test} does not lie below the contract prefix {prefix}"
                                    ),
                                ),
                                (
                                    Error::ForeignModule {
                                        target_module: target_module.clone(),
                                        prefix_module: prefix_module.clone(),
                                    },
                                    format!(
                                        "a contract in module {prefix_module} cannot scope a target in module {target_module}"
                                    ),
                                ),
                            ];

                            for (refusal, expected) in cases {
                                prop_assert_eq!(refusal.to_string(), expected);
                            }
                        }
                    }
                }
            }
        }

        #[expect(
            clippy::module_inception,
            reason = "the contract path mirrors the exact Rust source identity"
        )]
        mod error {
            #[expect(
                clippy::module_inception,
                reason = "the contract path mirrors the exact Rust source identity"
            )]
            mod error {
                mod source {
                    use crate::model::contract::Error;
                    use crate::model::function::Error as FunctionError;
                    use core::error::Error as _;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn exposes_only_generated_underlying_identity_failures(
                            detail in "[a-zA-Z0-9 ]{0,16}",
                            limit in any::<usize>(),
                            length in any::<usize>(),
                        ) {
                            let underlying = FunctionError::TooLong {
                                domain: "identifier length",
                                limit,
                                length,
                            };
                            let expected = underlying.to_string();
                            let wrapped = Error::Identity { source: underlying };
                            prop_assert_eq!(
                                wrapped.source().map(ToString::to_string),
                                Some(expected),
                            );

                            let refusals = [
                                Error::Empty { domain: "contract set" },
                                Error::TooLong {
                                    domain: "contract set size",
                                    limit,
                                    length,
                                },
                                Error::Malformed {
                                    domain: "runner binary ID",
                                    detail,
                                },
                                Error::OutsidePrefix {
                                    prefix: "model::tests::parse".to_owned(),
                                    test: "other::case".to_owned(),
                                },
                                Error::ForeignModule {
                                    target_module: "model".to_owned(),
                                    prefix_module: "other".to_owned(),
                                },
                            ];
                            prop_assert!(refusals.iter().all(|refusal| refusal.source().is_none()));
                        }
                    }
                }
            }
        }
    }

    mod binary_kind {
        mod name {
            use crate::model::contract::BinaryKind;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_the_stable_name_for_each_selected_kind(
                    (kind, expected) in prop::sample::select(&[
                        (BinaryKind::Library, "lib"),
                        (BinaryKind::Binary, "bin"),
                        (BinaryKind::Test, "test"),
                    ]),
                ) {
                    prop_assert_eq!(kind.name(), expected);
                }
            }
        }
    }

    mod test_class {
        mod module_name {
            use crate::model::contract::TestClass;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_the_module_for_each_selected_class(
                    (class, expected) in prop::sample::select(&[
                        (TestClass::Unit, "tests"),
                        (TestClass::Property, "proptests"),
                    ]),
                ) {
                    prop_assert_eq!(class.module_name(), expected);
                }
            }
        }

        mod name {
            use crate::model::contract::TestClass;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_the_name_for_each_selected_class(
                    (class, expected) in prop::sample::select(&[
                        (TestClass::Unit, "unit"),
                        (TestClass::Property, "property"),
                    ]),
                ) {
                    prop_assert_eq!(class.name(), expected);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::contract::TestClass;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_the_selected_class_name(
                            (class, expected) in prop::sample::select(&[
                                (TestClass::Unit, "unit"),
                                (TestClass::Property, "property"),
                            ]),
                        ) {
                            prop_assert_eq!(class.to_string(), expected);
                        }
                    }
                }
            }
        }
    }

    mod runner_binary_id {
        mod parse {
            use crate::model::contract::{Error, MAX_BINARY_ID_BYTES, RunnerBinaryId};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn accepts_generated_ids_and_rejects_each_invalid_shape(
                    spelling in "[A-Za-z0-9_:/-]{1,32}",
                ) {
                    let parsed = RunnerBinaryId::parse(&spelling)
                        .expect("the generated runner ID must parse");
                    prop_assert_eq!(parsed.text(), spelling.as_str());

                    prop_assert_eq!(
                        RunnerBinaryId::parse(""),
                        Err(Error::Empty { domain: "runner binary ID" }),
                    );
                    let length = MAX_BINARY_ID_BYTES.wrapping_add(1);
                    prop_assert_eq!(
                        RunnerBinaryId::parse(&"a".repeat(length)),
                        Err(Error::TooLong {
                            domain: "runner binary ID length",
                            limit: MAX_BINARY_ID_BYTES,
                            length,
                        }),
                    );
                    prop_assert_eq!(
                        RunnerBinaryId::parse(&format!("{spelling} ")),
                        Err(Error::Malformed {
                            domain: "runner binary ID",
                            detail: "character ' ' is not allowed in a binary ID".to_owned(),
                        }),
                    );
                }
            }
        }

        mod text {
            use crate::model::contract::RunnerBinaryId;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_runner_spellings(spelling in "[A-Za-z0-9_:/-]{1,32}") {
                    let id = RunnerBinaryId::parse(&spelling).expect("runner ID must parse");

                    prop_assert_eq!(id.text(), spelling);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::contract::RunnerBinaryId;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_runner_spellings(spelling in "[A-Za-z0-9_:/-]{1,32}") {
                            let id = RunnerBinaryId::parse(&spelling)
                                .expect("the generated runner ID must parse");

                            prop_assert_eq!(id.to_string(), spelling);
                        }
                    }
                }
            }
        }
    }

    mod test_binary_id {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::contract::{BinaryKind, RunnerBinaryId, TestBinaryId};
                    use crate::model::function::{PackageName, TargetName};
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_the_generated_runner_id_independently_of_other_fields(
                            package in "[a-z][a-z0-9_-]{0,7}",
                            target in "[a-z][a-z0-9_-]{0,7}",
                            kind in prop::sample::select(&[
                                BinaryKind::Library,
                                BinaryKind::Binary,
                                BinaryKind::Test,
                            ]),
                            runner in "[A-Za-z0-9_:/-]{1,32}",
                        ) {
                            let id = TestBinaryId {
                                package: PackageName::parse(&package)
                                    .expect("the generated package must parse"),
                                target: TargetName::parse(&target)
                                    .expect("the generated target must parse"),
                                kind,
                                runner_id: RunnerBinaryId::parse(&runner)
                                    .expect("the generated runner ID must parse"),
                            };

                            prop_assert_eq!(id.to_string(), runner);
                        }
                    }
                }
            }
        }
    }

    mod test_id {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::contract::{
                        BinaryKind, RunnerBinaryId, TestBinaryId, TestId, TestName,
                    };
                    use crate::model::function::{PackageName, TargetName};
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_binary_and_name_components(
                            runner in "[A-Za-z0-9_:/-]{1,32}",
                            components in prop::collection::vec("[a-z][a-z0-9_]{0,7}", 1..=8),
                        ) {
                            let name = components.join("::");
                            let id = TestId {
                                binary: TestBinaryId {
                                    package: PackageName::parse("other-package")
                                        .expect("the fixture package must parse"),
                                    target: TargetName::parse("other-target")
                                        .expect("the fixture target must parse"),
                                    kind: BinaryKind::Test,
                                    runner_id: RunnerBinaryId::parse(&runner)
                                        .expect("the generated runner ID must parse"),
                                },
                                name: TestName::parse(&name)
                                    .expect("the generated test name must parse"),
                            };

                            prop_assert_eq!(id.to_string(), format!("{runner}::{name}"));
                        }
                    }
                }
            }
        }
    }

    mod test_name {
        mod components {
            use crate::model::contract::{MAX_NAME_COMPONENTS, TestName};
            use crate::model::function::Identifier;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_components_in_order(
                    parts in prop::collection::vec(
                        "[a-z][a-z0-9_]{0,7}",
                        1..=MAX_NAME_COMPONENTS,
                    ),
                ) {
                    let name = TestName::parse(&parts.join("::"))
                        .expect("the generated name must parse");
                    let observed = name.components().map(Identifier::text)
                        .collect::<Vec<_>>();
                    let expected = parts.iter().map(String::as_str).collect::<Vec<_>>();

                    prop_assert_eq!(observed, expected);
                }
            }
        }

        mod parse {
            use crate::model::contract::{Error, MAX_NAME_COMPONENTS, TestName};
            use crate::model::function::Error as FunctionError;
            use core::iter::once;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn accepts_generated_names_and_refuses_invalid_depth_or_components(
                    head in "[a-z][a-z0-9_]{0,7}",
                    tail in prop::collection::vec("[a-z][a-z0-9_]{0,7}", 0..MAX_NAME_COMPONENTS),
                ) {
                    let name = once(head.as_str())
                        .chain(tail.iter().map(String::as_str))
                        .collect::<Vec<_>>()
                        .join("::");
                    let parsed = TestName::parse(&name).expect("the generated name must parse");
                    prop_assert_eq!(parsed.to_string(), name);

                    let single = TestName::parse(&head).expect("the head must parse alone");
                    prop_assert_eq!(single.to_string(), head.as_str());

                    prop_assert_eq!(
                        TestName::parse(""),
                        Err(Error::Identity {
                            source: FunctionError::Empty { domain: "identifier" },
                        }),
                    );
                    prop_assert_eq!(
                        TestName::parse(&format!("{head}::")),
                        Err(Error::Identity {
                            source: FunctionError::Empty { domain: "identifier" },
                        }),
                    );
                    prop_assert_eq!(
                        TestName::parse(&format!("{head}::bad name")),
                        Err(Error::Identity {
                            source: FunctionError::Malformed {
                                domain: "identifier",
                                detail: "character ' ' is not allowed in an identifier".to_owned(),
                            },
                        }),
                    );
                    let length = MAX_NAME_COMPONENTS.wrapping_add(1);
                    prop_assert_eq!(
                        TestName::parse(&vec![head.as_str(); length].join("::")),
                        Err(Error::TooLong {
                            domain: "test name depth",
                            limit: MAX_NAME_COMPONENTS,
                            length,
                        }),
                    );
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::contract::{MAX_NAME_COMPONENTS, TestName};
                    use core::fmt::{self, Write as _};
                    use core::iter::once;
                    use proptest::prelude::*;

                    struct RefusingWriter {
                        accepted: usize,
                    }

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the default methods route through write_str"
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
                        fn renders_generated_names_and_propagates_writer_refusals(
                            head in "[a-z][a-z0-9_]{0,7}",
                            tail in prop::collection::vec(
                                "[a-z][a-z0-9_]{0,7}",
                                1..MAX_NAME_COMPONENTS,
                            ),
                        ) {
                            let name_text = once(head.as_str())
                                .chain(tail.iter().map(String::as_str))
                                .collect::<Vec<_>>()
                                .join("::");
                            let name = TestName::parse(&name_text)
                                .expect("the generated name must parse");

                            prop_assert_eq!(name.to_string(), name_text);
                            prop_assert_eq!(
                                TestName::parse(&head)
                                    .expect("the head must parse alone")
                                    .to_string(),
                                head.as_str(),
                            );
                            for accepted in [0, 1] {
                                let mut sink = RefusingWriter { accepted };
                                prop_assert_eq!(write!(sink, "{name}"), Err(fmt::Error));
                            }
                        }
                    }
                }
            }
        }
    }

    fn legacy_prefix(owner: Owner, name: &str) -> ContractPrefix<Unit> {
        let function = FunctionKey {
            target: CargoTarget {
                package: PackageName::parse("witness").expect("the package must parse"),
                name: TargetName::parse("witness").expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner,
            name: Identifier::parse(name).expect("the function name must parse"),
        };
        ContractPrefix::for_function(&function).expect("the contract prefix must project")
    }

    fn legacy_generic_prefix(argument: &str) -> ContractPrefix<Unit> {
        legacy_prefix(
            Owner::Trait {
                trait_path: TraitPath::parse(&format!("From<{argument}>"))
                    .expect("the generated trait path must parse"),
                type_path: TypePath::parse("Error").expect("the implementing type path must parse"),
            },
            "from",
        )
    }

    struct LegacyWideningInput<'input> {
        type_name: &'input str,
        trait_context: &'input [String],
        method: &'input str,
        first_carrier: &'input str,
        second_carrier: &'input str,
        descendant_tail: &'input [String],
        leaf: &'input str,
        sibling: &'input str,
    }

    struct LegacyWideningCase {
        ancestor: ContractPrefix<Unit>,
        equal: ContractPrefix<Unit>,
        descendant: ContractPrefix<Unit>,
        sibling: ContractPrefix<Unit>,
        foreign: ContractPrefix<Unit>,
        current_ancestor: String,
        projected_ancestor: String,
        current_descendant: String,
        projected_descendant: String,
    }

    fn legacy_widening_case(input: &LegacyWideningInput<'_>) -> LegacyWideningCase {
        let trait_base = input
            .trait_context
            .iter()
            .map(String::as_str)
            .chain(once(input.method))
            .collect::<Vec<_>>()
            .join("::");
        let generic_owner = |carrier: &str| Owner::Trait {
            trait_path: TraitPath::parse(&format!("{trait_base}<{carrier}>"))
                .expect("the generated trait path must parse"),
            type_path: TypePath::parse(input.type_name)
                .expect("the generated implementing type path must parse"),
        };
        let ancestor = legacy_prefix(generic_owner(input.first_carrier), input.method);
        let equal = legacy_prefix(generic_owner(input.second_carrier), input.method);
        let descendant_type = once(input.type_name)
            .chain(input.trait_context.iter().map(String::as_str))
            .chain([input.method, input.method])
            .chain(input.descendant_tail.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("::");
        let descendant = legacy_prefix(
            Owner::Inherent {
                type_path: TypePath::parse(&descendant_type)
                    .expect("the generated descendant type path must parse"),
            },
            input.leaf,
        );
        let sibling_type = once(input.type_name)
            .chain(input.trait_context.iter().map(String::as_str))
            .chain([input.method, input.sibling])
            .collect::<Vec<_>>()
            .join("::");
        let sibling = legacy_prefix(
            Owner::Inherent {
                type_path: TypePath::parse(&sibling_type)
                    .expect("the generated sibling type path must parse"),
            },
            input.leaf,
        );
        let mut foreign = descendant.clone();
        foreign.module_path =
            ModulePath::parse("other").expect("the foreign module path must parse");
        let stem = once(input.type_name.to_ascii_lowercase())
            .chain(input.trait_context.iter().cloned())
            .collect::<Vec<_>>();
        let render = |components: Vec<String>| format!("tests::{}", components.join("::"));
        let current_ancestor = render(
            stem.iter()
                .cloned()
                .chain([
                    input.method.to_owned(),
                    input.first_carrier.to_ascii_lowercase(),
                ])
                .collect(),
        );
        let projected_ancestor = render(
            stem.iter()
                .cloned()
                .chain([input.method.to_owned(), input.method.to_owned()])
                .collect(),
        );
        let current_descendant = render(
            stem.iter()
                .cloned()
                .chain([input.method.to_owned(), input.method.to_owned()])
                .chain(input.descendant_tail.iter().cloned())
                .chain(once(input.leaf.to_owned()))
                .collect(),
        );

        LegacyWideningCase {
            ancestor,
            equal,
            descendant,
            sibling,
            foreign,
            current_ancestor,
            projected_ancestor,
            projected_descendant: current_descendant.clone(),
            current_descendant,
        }
    }

    /// Properties of `ContractPrefix::for_function`.
    mod contract_prefix {
        mod module_path {
            use crate::model::contract::{ContractPrefix, Property, Unit};
            use crate::model::function::{Identifier, ModulePath};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_nested_module_paths(
                    parent in "[a-z]{1,8}",
                    child in "[a-z]{1,8}",
                    function_name in "[a-z]{1,12}",
                ) {
                    let module = ModulePath::parse(&format!("{parent}::{child}"))
                        .expect("module must parse");
                    let function = Identifier::parse(&function_name).expect("function must parse");
                    let unit = ContractPrefix::<Unit>::new(module.clone(), function.clone());
                    let property = ContractPrefix::<Property>::new(module.clone(), function);
                    prop_assert_eq!(unit.module_path(), &module);
                    prop_assert_eq!(property.module_path(), &module);
                }
            }
        }

        mod contract {
            use crate::model::contract::{ContractPrefix, Property, Unit};
            use crate::model::function::{Identifier, ModulePath};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_contract_names(
                    module_name in "[a-z]{1,8}",
                    function_name in "[a-z]{1,12}",
                ) {
                    let module = ModulePath::parse(&module_name).expect("module must parse");
                    let function = Identifier::parse(&function_name).expect("function must parse");
                    let unit = ContractPrefix::<Unit>::new(module.clone(), function.clone());
                    let property = ContractPrefix::<Property>::new(module, function.clone());
                    prop_assert_eq!(unit.contract(), &function);
                    prop_assert_eq!(property.contract(), &function);
                }
            }
        }

        mod class {
            use crate::model::contract::{ContractPrefix, Property, TestClass, Unit};
            use crate::model::function::{Identifier, ModulePath};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn class_is_independent_of_the_namespace(
                    module_name in "[a-z]{1,8}",
                    function_name in "[a-z]{1,12}",
                ) {
                    let module = ModulePath::parse(&module_name).expect("module must parse");
                    let function = Identifier::parse(&function_name).expect("function must parse");
                    let unit = ContractPrefix::<Unit>::new(module.clone(), function.clone());
                    let property = ContractPrefix::<Property>::new(module, function);
                    prop_assert_eq!(unit.class(), TestClass::Unit);
                    prop_assert_eq!(property.class(), TestClass::Property);
                }
            }
        }

        mod new {
            use crate::model::contract::{ContractPrefix, TestName, Unit};
            use crate::model::function::{Identifier, ModulePath};
            use proptest::prelude::{ProptestConfig, prop_assert, proptest};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(16))]

                #[test]
                fn every_bounded_function_name_owns_its_exact_leaf(
                    function in "[a-z][a-z0-9_]{0,15}",
                    case in "[a-z][a-z0-9_]{0,15}"
                ) {
                    let prefix = ContractPrefix::<Unit>::new(
                        ModulePath::default(),
                        Identifier::parse(&function).expect("the generated function must parse"),
                    );
                    let test = TestName::parse(&format!("tests::{function}::{case}"))
                        .expect("the generated test must parse");

                    let covered = prefix.covers(&test);

                    prop_assert!(covered);
                }
            }
        }

        mod for_function {
            use crate::model::contract::{ContractPrefix, Unit};
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName, TraitPath, TypePath,
            };
            use proptest::prelude::{ProptestConfig, prop_assert, proptest};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn projects_every_owner_to_lowercase_module_spelling(
                    owner in "[A-Z][A-Za-z0-9_]{0,31}"
                ) {
                    let function = FunctionKey {
                        target: CargoTarget {
                            package: PackageName::parse("witness")
                                .expect("the package must parse"),
                            name: TargetName::parse("witness")
                                .expect("the target must parse"),
                            kind: TargetKind::Library,
                        },
                        module_path: ModulePath::default(),
                        owner: Owner::Inherent {
                            type_path: TypePath::parse(&owner)
                                .expect("the generated type path must parse"),
                        },
                        name: Identifier::parse("parse")
                            .expect("the function name must parse"),
                    };

                    let prefix = ContractPrefix::<Unit>::for_function(&function)
                        .expect("the bounded owner must project")
                        .to_string();
                    let free = FunctionKey {
                        owner: Owner::Free,
                        ..function.clone()
                    };
                    let trait_method = FunctionKey {
                        owner: Owner::Trait {
                            trait_path: TraitPath::parse("fmt::Display")
                                .expect("the trait path must parse"),
                            type_path: TypePath::parse("IPv6Addr")
                                .expect("the type path must parse"),
                        },
                        ..function.clone()
                    };
                    let mut deep = free.clone();
                    deep.module_path = ModulePath::parse(&vec!["m"; 30].join("::"))
                        .expect("the deep module must parse");
                    let mut boundary = free.clone();
                    boundary.module_path = ModulePath::parse(&vec!["m"; 29].join("::"))
                        .expect("the boundary module must parse");
                    let separated = FunctionKey {
                        owner: Owner::Inherent {
                            type_path: TypePath::parse("A_Bc")
                                .expect("the separated owner must parse"),
                        },
                        ..free.clone()
                    };
                    let long_owner = format!("{}a", "aA".repeat(127));
                    let unprojectable = FunctionKey {
                        owner: Owner::Inherent {
                            type_path: TypePath::parse(&long_owner)
                                .expect("the source owner must parse"),
                        },
                        ..function
                    };
                    let unprojectable_trait = FunctionKey {
                        owner: Owner::Trait {
                            trait_path: TraitPath::parse(&long_owner)
                                .expect("the source trait must parse"),
                            type_path: TypePath::parse("Url")
                                .expect("the source owner must parse"),
                        },
                        ..free.clone()
                    };
                    let unprojectable_trait_type = FunctionKey {
                        owner: Owner::Trait {
                            trait_path: TraitPath::parse("fmt::Display")
                                .expect("the source trait must parse"),
                            type_path: TypePath::parse(&long_owner)
                                .expect("the source owner must parse"),
                        },
                        ..free.clone()
                    };
                    let unprojectable_carrier = FunctionKey {
                        owner: Owner::Trait {
                            trait_path: TraitPath::parse(&format!("TryFrom<{long_owner}>") )
                                .expect("the source trait must parse"),
                            type_path: TypePath::parse("Workflow")
                                .expect("the source owner must parse"),
                        },
                        name: Identifier::parse("try_from")
                            .expect("the function name must parse"),
                        ..free.clone()
                    };
                    let matching_generic_trait = FunctionKey {
                        owner: Owner::Trait {
                            trait_path: TraitPath::parse("TryFrom<raw::RawWorkflow<T>>")
                                .expect("the source trait must parse"),
                            type_path: TypePath::parse("Workflow")
                                .expect("the source owner must parse"),
                        },
                        name: Identifier::parse("try_from")
                            .expect("the function name must parse"),
                        ..free.clone()
                    };

                    let free_prefix = ContractPrefix::<Unit>::for_function(&free);
                    let trait_prefix = ContractPrefix::<Unit>::for_function(&trait_method);
                    let boundary_prefix = ContractPrefix::<Unit>::for_function(&boundary);
                    let separated_prefix = ContractPrefix::<Unit>::for_function(&separated);
                    let deep_prefix = ContractPrefix::<Unit>::for_function(&deep);
                    let refused_prefix = ContractPrefix::<Unit>::for_function(&unprojectable);
                    let refused_trait =
                        ContractPrefix::<Unit>::for_function(&unprojectable_trait);
                    let refused_trait_type =
                        ContractPrefix::<Unit>::for_function(&unprojectable_trait_type);
                    let refused_carrier =
                        ContractPrefix::<Unit>::for_function(&unprojectable_carrier);
                    let matching_generic =
                        ContractPrefix::<Unit>::for_function(&matching_generic_trait);

                    prop_assert!(prefix
                        .split("::")
                        .nth(1)
                        .is_some_and(|component| component
                            .chars()
                            .all(|character| !character.is_ascii_uppercase())));
                    prop_assert!(free_prefix.is_ok());
                    prop_assert!(matches!(
                        trait_prefix.as_ref().map(ToString::to_string),
                        Ok(rendered)
                            if rendered == "tests::i_pv6_addr::fmt::display::parse"
                    ), "numeric acronym boundaries must project exactly");
                    prop_assert!(boundary_prefix.is_ok());
                    prop_assert!(matches!(
                        separated_prefix.as_ref().map(ToString::to_string),
                        Ok(rendered) if rendered == "tests::a_bc::parse"
                    ), "an underscore before a capitalized word must not be duplicated");
                    prop_assert!(deep_prefix.is_err());
                    prop_assert!(refused_prefix.is_err());
                    prop_assert!(refused_trait.is_err());
                    prop_assert!(refused_trait_type.is_err());
                    prop_assert!(refused_carrier.is_err());
                    prop_assert!(matches!(
                        matching_generic.as_ref().map(ToString::to_string),
                        Ok(rendered)
                            if rendered
                                == "tests::workflow::try_from::raw::raw_workflow"
                    ));
                }
            }
        }

        mod for_class {
            use crate::model::contract::{ContractPrefix, Property, Unit};
            use crate::model::function::{Identifier, ModulePath};
            use proptest::prelude::{ProptestConfig, prop_assert_eq, proptest};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(16))]

                #[test]
                fn changing_class_preserves_every_structural_component(
                    function in "[a-z][a-z0-9_]{0,15}"
                ) {
                    let unit = ContractPrefix::<Unit>::new(
                        ModulePath::default(),
                        Identifier::parse(&function).expect("the generated function must parse"),
                    );

                    let property = unit.for_class::<Property>();

                    prop_assert_eq!(property.to_string(), format!("proptests::{function}"));
                }
            }
        }

        mod is_prefix_of {
            use crate::model::contract::{ContractPrefix, Unit};
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName, TypePath,
            };
            use proptest::prelude::{ProptestConfig, prop_assert, proptest};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(16))]

                #[test]
                fn every_owner_extension_preserves_only_the_ancestor_direction(
                    owner in "[a-m][a-m0-9_]{0,15}",
                    function in "[a-z][a-z0-9_]{0,15}",
                    sibling in "[n-z][n-z0-9_]{0,15}",
                ) {
                    let ancestor = ContractPrefix::<Unit>::new(
                        ModulePath::default(),
                        Identifier::parse(&owner).expect("the owner must parse"),
                    );
                    let method = FunctionKey {
                        target: CargoTarget {
                            package: PackageName::parse("witness")
                                .expect("the package must parse"),
                            name: TargetName::parse("witness")
                                .expect("the target must parse"),
                            kind: TargetKind::Library,
                        },
                        module_path: ModulePath::default(),
                        owner: Owner::Inherent {
                            type_path: TypePath::parse(&owner)
                                .expect("the owner path must parse"),
                        },
                        name: Identifier::parse(&function)
                            .expect("the function must parse"),
                    };
                    let descendant = ContractPrefix::<Unit>::for_function(&method)
                        .expect("the method must project");
                    let disjoint = ContractPrefix::<Unit>::new(
                        ModulePath::default(),
                        Identifier::parse(&sibling).expect("the sibling must parse"),
                    );
                    let foreign = ContractPrefix::<Unit>::new(
                        ModulePath::parse("other").expect("the foreign module must parse"),
                        Identifier::parse(&owner).expect("the foreign function must parse"),
                    );

                    prop_assert!(ancestor.is_prefix_of(&ancestor));
                    prop_assert!(ancestor.is_prefix_of(&descendant));
                    prop_assert!(!descendant.is_prefix_of(&ancestor));
                    prop_assert!(!ancestor.is_prefix_of(&disjoint));
                    prop_assert!(!ancestor.is_prefix_of(&foreign));
                }
            }
        }

        mod covers {
            use crate::model::contract::{ContractPrefix, Property, TestName, Unit};
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName, TraitPath, TypePath,
            };
            use proptest::prelude::{ProptestConfig, prop_assert_eq, proptest};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(16))]

                #[test]
                fn only_the_exact_class_function_and_single_leaf_are_covered(
                    function in "[a-z][a-z0-9_]{0,15}",
                    case in "[a-z][a-z0-9_]{0,15}"
                ) {
                    let unit = ContractPrefix::<Unit>::new(
                        ModulePath::default(),
                        Identifier::parse(&function).expect("the generated function must parse"),
                    );
                    let exact = TestName::parse(&format!("tests::{function}::{case}"))
                        .expect("the exact test must parse");
                    let nested = TestName::parse(&format!("tests::{function}::nested::{case}"))
                        .expect("the nested test must parse");
                    let property = TestName::parse(&format!("proptests::{function}::{case}"))
                        .expect("the property test must parse");
                    let other_function = TestName::parse(&format!("tests::other::{case}"))
                        .expect("the other-function test must parse");
                    let no_case = TestName::parse(&format!("tests::{function}"))
                        .expect("the leafless test name must parse");
                    let module_prefix = ContractPrefix::<Unit>::new(
                        ModulePath::parse("model").expect("the module must parse"),
                        Identifier::parse(&function).expect("the function must parse"),
                    );
                    let module_exact = TestName::parse(&format!(
                        "model::tests::{function}::{case}"
                    ))
                    .expect("the module test must parse");
                    let other_module = TestName::parse(&format!(
                        "other::tests::{function}::{case}"
                    ))
                    .expect("the other-module test must parse");
                    let mut owner_key = FunctionKey {
                        target: CargoTarget {
                            package: PackageName::parse("witness")
                                .expect("the package must parse"),
                            name: TargetName::parse("witness")
                                .expect("the target must parse"),
                            kind: TargetKind::Library,
                        },
                        module_path: ModulePath::default(),
                        owner: Owner::Free,
                        name: Identifier::parse(&function).expect("the function must parse"),
                    };
                    owner_key.owner = Owner::Inherent {
                        type_path: TypePath::parse("RunId").expect("the owner must parse"),
                    };
                    let owner_prefix = ContractPrefix::<Unit>::for_function(&owner_key)
                        .expect("the owner must project");
                    let owner_exact = TestName::parse(&format!(
                        "tests::run_id::{function}::{case}"
                    ))
                    .expect("the owner test must parse");
                    let other_owner = TestName::parse(&format!(
                        "tests::other::{function}::{case}"
                    ))
                    .expect("the other-owner test must parse");
                    let generic_key = FunctionKey {
                        owner: Owner::Trait {
                            trait_path: TraitPath::parse("TryFrom<raw::RawWorkflow<T>>")
                                .expect("the trait path must parse"),
                            type_path: TypePath::parse("Workflow")
                                .expect("the implementing type must parse"),
                        },
                        name: Identifier::parse("try_from")
                            .expect("the function name must parse"),
                        ..owner_key
                    };
                    let generic_prefix = ContractPrefix::<Unit>::for_function(&generic_key)
                        .expect("the generic owner must project");
                    let generic_exact = TestName::parse(&format!(
                        "tests::workflow::try_from::raw::raw_workflow::{case}"
                    ))
                    .expect("the generic test must parse");
                    let generic_mismatch = TestName::parse(&format!(
                        "tests::workflow::try_from::other::{case}"
                    ))
                    .expect("the mismatched generic test must parse");

                    let observed = [
                        unit.covers(&exact),
                        unit.covers(&nested),
                        unit.covers(&property),
                        unit.covers(&other_function),
                        unit.covers(&no_case),
                        unit.for_class::<Property>().covers(&property),
                        module_prefix.covers(&module_exact),
                        module_prefix.covers(&other_module),
                        owner_prefix.covers(&owner_exact),
                        owner_prefix.covers(&other_owner),
                        generic_prefix.covers(&generic_exact),
                        generic_prefix.covers(&generic_mismatch),
                    ];

                    prop_assert_eq!(
                        observed,
                        [
                            true, false, false, false, false, true, true, false, true, false, true,
                            false,
                        ]
                    );
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::contract::{ContractPrefix, Unit};
                    use crate::model::function::{
                        CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName,
                        TargetKind, TargetName, TraitPath, TypePath,
                    };
                    use core::fmt::{self, Write as _};
                    use proptest::prelude::{
                        ProptestConfig, prop_assert, prop_assert_eq, proptest,
                    };

                    struct RefusingWriter {
                        accepted: usize,
                    }

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the provided defaults for the remaining methods route through write_str"
                    )]
                    impl fmt::Write for RefusingWriter {
                        fn write_str(&mut self, _text: &str) -> fmt::Result {
                            let Some(remaining) = self.accepted.checked_sub(1) else {
                                return Err(fmt::Error);
                            };
                            self.accepted = remaining;
                            Ok(())
                        }
                    }

                    proptest! {
                        #![proptest_config(ProptestConfig::with_cases(16))]

                        #[test]
                        fn rendering_is_structural_and_propagates_write_refusals(
                            owner in "[A-Z][A-Za-z0-9]{0,15}"
                        ) {
                            let function = FunctionKey {
                                target: CargoTarget {
                                    package: PackageName::parse("witness")
                                        .expect("the package must parse"),
                                    name: TargetName::parse("witness")
                                        .expect("the target must parse"),
                                    kind: TargetKind::Library,
                                },
                                module_path: ModulePath::parse("model")
                                    .expect("the module must parse"),
                                owner: Owner::Inherent {
                                    type_path: TypePath::parse(&owner)
                                        .expect("the generated owner must parse"),
                                },
                                name: Identifier::parse("parse")
                                    .expect("the function must parse"),
                            };
                            let prefix = ContractPrefix::<Unit>::for_function(&function)
                                .expect("the bounded owner must project");
                            let root = ContractPrefix::<Unit>::new(
                                ModulePath::default(),
                                Identifier::parse("parse").expect("the function must parse"),
                            );
                            let generic_function = FunctionKey {
                                owner: Owner::Trait {
                                    trait_path: TraitPath::parse("TryFrom<raw::RawWorkflow<T>>")
                                        .expect("the trait path must parse"),
                                    type_path: TypePath::parse("Workflow")
                                        .expect("the implementing type must parse"),
                                },
                                name: Identifier::parse("try_from")
                                    .expect("the function name must parse"),
                                ..function
                            };
                            let generic = ContractPrefix::<Unit>::for_function(&generic_function)
                                .expect("the generic owner must project");

                            let rendered = prefix.to_string();
                            let generic_rendered = generic.to_string();
                            let failures = (0..5)
                                .map(|accepted| {
                                    let mut sink = RefusingWriter { accepted };
                                    write!(sink, "{prefix}") == Err(fmt::Error)
                                })
                                .collect::<Vec<_>>();
                            let mut root_sink = RefusingWriter { accepted: 0 };
                            let root_failure = write!(root_sink, "{root}") == Err(fmt::Error);
                            let generic_failures = (0..=8)
                                .map(|accepted| {
                                    let mut sink = RefusingWriter { accepted };
                                    write!(sink, "{generic}") == Err(fmt::Error)
                                })
                                .collect::<Vec<_>>();

                            prop_assert!(rendered.starts_with("model::tests::"));
                            prop_assert!(rendered.ends_with("::parse"));
                            prop_assert_eq!(
                                generic_rendered,
                                "model::tests::workflow::try_from::raw::raw_workflow"
                            );
                            prop_assert_eq!(failures.first(), Some(&true));
                            prop_assert!(generic_failures.iter().any(|failed| *failed));
                            prop_assert!(root_failure);
                        }
                    }
                }
            }
        }

        mod legacy_projection {
            use proptest::prelude::{ProptestConfig, prop_assert_eq, proptest};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(16))]

                #[test]
                fn projects_every_bounded_generic_owner_to_the_frozen_prefix(
                    argument in "[A-Z][A-Za-z0-9_]{0,7}",
                ) {
                    let projected = super::super::legacy_generic_prefix(&argument)
                        .legacy_projection();

                    prop_assert_eq!(projected.to_string(), "tests::error::from::from");
                }
            }
        }
    }

    mod legacy_contract_prefix {
        mod structural_cmp {
            use proptest::prelude::{ProptestConfig, proptest};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn keeps_every_generated_structural_descendant_contiguous(
                    argument in "[A-Z][A-Za-z0-9_]{0,7}",
                    interference in "[g-z][a-z0-9_]{0,3}",
                ) {
                    super::super::super::tests::legacy_contract_prefix::structural_cmp::final_structural_order_assertion(
                        &argument,
                        &interference,
                    );
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::function::ModulePath;
                    use core::fmt::{self, Write as _};
                    use proptest::prelude::{
                        ProptestConfig, prop_assert, prop_assert_eq, proptest,
                    };

                    struct RefusingWriter {
                        accepted: usize,
                    }

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the provided defaults for the remaining methods route through write_str"
                    )]
                    impl fmt::Write for RefusingWriter {
                        fn write_str(&mut self, _text: &str) -> fmt::Result {
                            let Some(remaining) = self.accepted.checked_sub(1) else {
                                return Err(fmt::Error);
                            };
                            self.accepted = remaining;
                            Ok(())
                        }
                    }

                    proptest! {
                        #![proptest_config(ProptestConfig::with_cases(16))]

                        #[test]
                        fn renders_every_bounded_frozen_projection(
                            argument in "[A-Z][A-Za-z0-9_]{0,7}",
                        ) {
                            let root_current =
                                super::super::super::super::legacy_generic_prefix(&argument);
                            let projected = root_current.legacy_projection();
                            let mut nested_current = root_current;
                            nested_current.module_path = ModulePath::parse("model")
                                .expect("the nested module must parse");
                            let nested = nested_current.legacy_projection();
                            let all_writes_refused = (0..5).all(|accepted| {
                                let mut sink = RefusingWriter { accepted };
                                write!(sink, "{nested}") == Err(fmt::Error)
                            });

                            prop_assert_eq!(projected.to_string(), "tests::error::from::from");
                            prop_assert_eq!(
                                nested.to_string(),
                                "model::tests::error::from::from"
                            );
                            prop_assert!(all_writes_refused);
                        }
                    }
                }
            }
        }
    }

    mod legacy_contract_prefix_widening {
        mod from_projected_order {
            use crate::model::contract::LegacyContractPrefixWidening;
            use proptest::collection::vec as vec_strategy;
            use proptest::prelude::{
                ProptestConfig, prop_assert, prop_assert_eq, prop_assert_ne, proptest,
            };

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn classifies_every_bounded_projected_relation(
                    type_name in "[A-M][a-m]{0,5}",
                    trait_context in vec_strategy("[a-m][a-m0-9_]{0,3}", 0..3),
                    method in "[a-m][a-m0-9_]{0,3}",
                    first_carrier in "[A-M][a-m]{0,5}",
                    second_carrier in "[N-Z][n-z]{0,5}",
                    descendant_tail in vec_strategy("[a-m][a-m0-9_]{0,3}", 0..3),
                    leaf in "[a-m][a-m0-9_]{0,3}",
                    sibling in "[n-z][n-z0-9_]{0,3}",
                ) {
                    let case = super::super::legacy_widening_case(
                        &super::super::LegacyWideningInput {
                            type_name: &type_name,
                            trait_context: &trait_context,
                            method: &method,
                            first_carrier: &first_carrier,
                            second_carrier: &second_carrier,
                            descendant_tail: &descendant_tail,
                            leaf: &leaf,
                            sibling: &sibling,
                        },
                    );
                    let proof = LegacyContractPrefixWidening::from_projected_order(
                        case.ancestor.clone(),
                        case.descendant.clone(),
                    );
                    let equal = LegacyContractPrefixWidening::from_projected_order(
                        case.ancestor.clone(),
                        case.equal.clone(),
                    );
                    let reverse = LegacyContractPrefixWidening::from_projected_order(
                        case.descendant,
                        case.ancestor.clone(),
                    );
                    let sibling_proof = LegacyContractPrefixWidening::from_projected_order(
                        case.ancestor.clone(),
                        case.sibling,
                    );
                    let foreign_proof = LegacyContractPrefixWidening::from_projected_order(
                        case.ancestor.clone(),
                        case.foreign,
                    );

                    prop_assert_eq!(case.ancestor.to_string(), case.current_ancestor);
                    prop_assert_eq!(
                        case.ancestor.legacy_projection().to_string(),
                        case.projected_ancestor,
                    );
                    prop_assert_ne!(&case.ancestor, &case.equal);
                    prop_assert_eq!(
                        case.ancestor.legacy_projection(),
                        case.equal.legacy_projection(),
                    );
                    prop_assert!(proof.is_some());
                    prop_assert_eq!(
                        [equal, reverse, sibling_proof, foreign_proof],
                        [None, None, None, None],
                    );
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::contract::LegacyContractPrefixWidening;
                    use proptest::collection::vec as vec_strategy;
                    use proptest::prelude::{ProptestConfig, prop_assert_eq, proptest};

                    proptest! {
                        #![proptest_config(ProptestConfig::with_cases(32))]

                        #[test]
                        fn renders_every_exact_derived_structural_pair(
                            type_name in "[A-M][a-m]{0,5}",
                            trait_context in vec_strategy(
                                "[a-m][a-m0-9_]{0,3}",
                                0..3,
                            ),
                            method in "[a-m][a-m0-9_]{0,3}",
                            first_carrier in "[A-M][a-m]{0,5}",
                            second_carrier in "[N-Z][n-z]{0,5}",
                            descendant_tail in vec_strategy(
                                "[a-m][a-m0-9_]{0,3}",
                                0..3,
                            ),
                            leaf in "[a-m][a-m0-9_]{0,3}",
                            sibling in "[n-z][n-z0-9_]{0,3}",
                        ) {
                            let case = super::super::super::super::legacy_widening_case(
                                &super::super::super::super::LegacyWideningInput {
                                    type_name: &type_name,
                                    trait_context: &trait_context,
                                    method: &method,
                                    first_carrier: &first_carrier,
                                    second_carrier: &second_carrier,
                                    descendant_tail: &descendant_tail,
                                    leaf: &leaf,
                                    sibling: &sibling,
                                },
                            );
                            let proof = LegacyContractPrefixWidening::from_projected_order(
                                case.ancestor,
                                case.descendant,
                            )
                            .expect("the generated pair must widen");
                            let expected = format!(
                                "current unit contract prefixes {} and {} to strict ancestor {} \
                                 and descendant {}",
                                case.current_ancestor,
                                case.current_descendant,
                                case.projected_ancestor,
                                case.projected_descendant,
                            );

                            prop_assert_eq!(proof.to_string(), expected);
                        }
                    }
                }
            }
        }
    }

    mod contract_set {
        mod union {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, Error, MAX_CONTRACT_TESTS, RunnerBinaryId,
                TestBinaryId, TestId, TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName,
            };
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(16))]

                #[test]
                fn preserves_generated_union_and_refusal_contracts(
                    name in "[a-m][a-z]{0,7}",
                ) {
                    let cargo_target = CargoTarget {
                        package: PackageName::parse("witness").expect("package must parse"),
                        name: TargetName::parse("witness").expect("target must parse"),
                        kind: TargetKind::Library,
                    };
                    let module = ModulePath::parse("model").expect("module must parse");
                    let target = FunctionKey {
                        target: cargo_target.clone(),
                        module_path: module.clone(),
                        owner: Owner::Free,
                        name: Identifier::parse("private").expect("function must parse"),
                    };
                    let prefix = ContractPrefix::<Unit>::new(
                        module.clone(),
                        Identifier::parse(&name).expect("contract must parse"),
                    );
                    let zeta = ContractPrefix::<Unit>::new(
                        module,
                        Identifier::parse("zeta").expect("contract must parse"),
                    );
                    let binary = TestBinaryId {
                        package: cargo_target.package,
                        target: cargo_target.name,
                        kind: BinaryKind::Library,
                        runner_id: RunnerBinaryId::parse("witness")
                            .expect("runner ID must parse"),
                    };
                    let covered = TestId {
                        binary: binary.clone(),
                        name: TestName::parse(&format!("model::tests::{name}::works"))
                            .expect("test name must parse"),
                    };
                    let zeta_test = TestId {
                        binary,
                        name: TestName::parse("model::tests::zeta::works")
                            .expect("test name must parse"),
                    };
                    let set = ContractSet::union(
                        target.clone(),
                        vec![zeta.clone(), prefix.clone(), prefix.clone()],
                        vec![zeta_test.clone(), covered.clone(), covered.clone()],
                    ).expect("generated union must build");

                    prop_assert_eq!(set.target(), &target);
                    prop_assert_eq!(set.prefixes().cloned().collect::<Vec<_>>(),
                        vec![prefix.clone(), zeta]);
                    prop_assert_eq!(set.tests().cloned().collect::<Vec<_>>(),
                        vec![covered.clone(), zeta_test.clone()]);

                    let foreign = ContractPrefix::<Unit>::new(
                        ModulePath::parse("other").expect("foreign module must parse"),
                        Identifier::parse(&name).expect("contract must parse"),
                    );
                    prop_assert_eq!(
                        ContractSet::union(target.clone(), vec![foreign], vec![covered.clone()]),
                        Err(Error::ForeignModule {
                            target_module: "model".to_owned(),
                            prefix_module: "other".to_owned(),
                        }),
                    );
                    prop_assert_eq!(
                        ContractSet::<Unit>::union(target.clone(), Vec::new(),
                            vec![covered.clone()]),
                        Err(Error::Empty { domain: "contract scope" }),
                    );

                    let length = MAX_CONTRACT_TESTS.wrapping_add(1);
                    prop_assert_eq!(
                        ContractSet::union(target.clone(), vec![prefix.clone()],
                            vec![covered; length]),
                        Err(Error::TooLong {
                            domain: "contract set size",
                            limit: MAX_CONTRACT_TESTS,
                            length,
                        }),
                    );
                    prop_assert_eq!(
                        ContractSet::union(target.clone(), vec![prefix.clone()],
                            vec![zeta_test.clone()]),
                        Err(Error::OutsidePrefix {
                            prefix: prefix.to_string(),
                            test: zeta_test.to_string(),
                        }),
                    );
                    prop_assert_eq!(
                        ContractSet::union(target, vec![prefix], Vec::new()),
                        Err(Error::Empty { domain: "contract set" }),
                    );
                }
            }
        }

        mod new {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName,
            };
            use proptest::prelude::*;

            const FIRST_SIZE: usize = 1;
            const LAST_SIZE: usize = 12;

            proptest! {
                #[test]
                fn retains_generated_covered_tests(
                    names in prop::collection::btree_set("[a-z]{1,8}", FIRST_SIZE..LAST_SIZE),
                ) {
                    let cargo_target = CargoTarget {
                        package: PackageName::parse("witness").expect("package must parse"),
                        name: TargetName::parse("witness").expect("target must parse"),
                        kind: TargetKind::Library,
                    };
                    let function = FunctionKey {
                        target: cargo_target.clone(),
                        module_path: ModulePath::default(),
                        owner: Owner::Free,
                        name: Identifier::parse("verify").expect("function must parse"),
                    };
                    let prefix = ContractPrefix::<Unit>::new(
                        ModulePath::default(),
                        Identifier::parse("verify").expect("contract must parse"),
                    );
                    let binary = TestBinaryId {
                        package: cargo_target.package,
                        target: cargo_target.name,
                        kind: BinaryKind::Library,
                        runner_id: RunnerBinaryId::parse("witness")
                            .expect("runner ID must parse"),
                    };
                    let tests = names.iter().map(|name| TestId {
                        binary: binary.clone(),
                        name: TestName::parse(&format!("tests::verify::{name}"))
                            .expect("test name must parse"),
                    }).collect::<Vec<_>>();
                    let set = ContractSet::new(function.clone(), prefix.clone(), tests.clone())
                        .expect("generated contract set must build");

                    prop_assert_eq!(set.target(), &function);
                    prop_assert_eq!(set.prefixes().collect::<Vec<_>>(), vec![&prefix]);
                    prop_assert_eq!(set.tests().cloned().collect::<Vec<_>>(), tests);
                }
            }
        }

        mod target {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName,
            };
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_generated_targets_independently_of_the_contract(
                    name in "[a-z]{1,8}",
                ) {
                    let cargo_target = CargoTarget {
                        package: PackageName::parse("witness").expect("package must parse"),
                        name: TargetName::parse("witness").expect("target must parse"),
                        kind: TargetKind::Library,
                    };
                    let target = FunctionKey {
                        target: cargo_target.clone(),
                        module_path: ModulePath::default(),
                        owner: Owner::Free,
                        name: Identifier::parse(&name).expect("function must parse"),
                    };
                    let prefix = ContractPrefix::<Unit>::new(
                        ModulePath::default(),
                        Identifier::parse("verify").expect("contract must parse"),
                    );
                    let test = TestId {
                        binary: TestBinaryId {
                            package: cargo_target.package,
                            target: cargo_target.name,
                            kind: BinaryKind::Library,
                            runner_id: RunnerBinaryId::parse("witness")
                                .expect("runner ID must parse"),
                        },
                        name: TestName::parse("tests::verify::works")
                            .expect("test name must parse"),
                    };
                    let set = ContractSet::new(target.clone(), prefix, vec![test])
                        .expect("generated scoped set must build");

                    prop_assert_eq!(set.target(), &target);
                }
            }
        }

        mod scope {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName,
            };
            use proptest::prelude::*;

            const FIRST_SIZE: usize = 1;
            const LAST_SIZE: usize = 12;

            proptest! {
                #[test]
                fn renders_generated_prefixes_in_canonical_order(
                    names in prop::collection::btree_set("[a-z]{1,8}", FIRST_SIZE..LAST_SIZE),
                ) {
                    let cargo_target = CargoTarget {
                        package: PackageName::parse("witness").expect("package must parse"),
                        name: TargetName::parse("witness").expect("target must parse"),
                        kind: TargetKind::Library,
                    };
                    let function = FunctionKey {
                        target: cargo_target.clone(),
                        module_path: ModulePath::default(),
                        owner: Owner::Free,
                        name: Identifier::parse("helper").expect("function must parse"),
                    };
                    let binary = TestBinaryId {
                        package: cargo_target.package,
                        target: cargo_target.name,
                        kind: BinaryKind::Library,
                        runner_id: RunnerBinaryId::parse("witness")
                            .expect("runner ID must parse"),
                    };
                    let prefixes = names.iter().map(|name| {
                        ContractPrefix::<Unit>::new(
                            ModulePath::default(),
                            Identifier::parse(name).expect("contract must parse"),
                        )
                    }).collect::<Vec<_>>();
                    let tests = names.iter().map(|name| TestId {
                        binary: binary.clone(),
                        name: TestName::parse(&format!("tests::{name}::works"))
                            .expect("test name must parse"),
                    }).collect();
                    let mut reversed = prefixes.clone();
                    reversed.reverse();
                    let set = ContractSet::union(function, reversed, tests)
                        .expect("generated scoped set must build");
                    let expected = prefixes.iter().map(ToString::to_string)
                        .collect::<Vec<_>>().join(", ");

                    prop_assert_eq!(set.scope(), expected);
                }
            }
        }

        mod prefixes {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName,
            };
            use proptest::prelude::*;

            const FIRST_SIZE: usize = 1;
            const LAST_SIZE: usize = 12;

            proptest! {
                #[test]
                fn returns_generated_prefixes_in_canonical_order(
                    names in prop::collection::btree_set("[a-z]{1,8}", FIRST_SIZE..LAST_SIZE),
                ) {
                    let cargo_target = CargoTarget {
                        package: PackageName::parse("witness").expect("package must parse"),
                        name: TargetName::parse("witness").expect("target must parse"),
                        kind: TargetKind::Library,
                    };
                    let function = FunctionKey {
                        target: cargo_target.clone(),
                        module_path: ModulePath::default(),
                        owner: Owner::Free,
                        name: Identifier::parse("helper").expect("function must parse"),
                    };
                    let binary = TestBinaryId {
                        package: cargo_target.package,
                        target: cargo_target.name,
                        kind: BinaryKind::Library,
                        runner_id: RunnerBinaryId::parse("witness")
                            .expect("runner ID must parse"),
                    };
                    let prefixes = names.iter().map(|name| {
                        ContractPrefix::<Unit>::new(
                            ModulePath::default(),
                            Identifier::parse(name).expect("contract must parse"),
                        )
                    }).collect::<Vec<_>>();
                    let tests = names.iter().map(|name| TestId {
                        binary: binary.clone(),
                        name: TestName::parse(&format!("tests::{name}::works"))
                            .expect("test name must parse"),
                    }).collect();
                    let mut reversed = prefixes.clone();
                    reversed.reverse();
                    let set = ContractSet::union(function, reversed, tests)
                        .expect("generated scoped set must build");

                    prop_assert_eq!(set.prefixes().cloned().collect::<Vec<_>>(), prefixes);
                }
            }
        }

        mod tests {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName,
            };
            use proptest::prelude::*;

            const FIRST_SIZE: usize = 1;
            const LAST_SIZE: usize = 12;

            proptest! {
                #[test]
                fn returns_generated_tests_in_canonical_order(
                    names in prop::collection::btree_set("[a-z]{1,8}", FIRST_SIZE..LAST_SIZE),
                ) {
                    let cargo_target = CargoTarget {
                        package: PackageName::parse("witness").expect("package must parse"),
                        name: TargetName::parse("witness").expect("target must parse"),
                        kind: TargetKind::Library,
                    };
                    let function = FunctionKey {
                        target: cargo_target.clone(),
                        module_path: ModulePath::default(),
                        owner: Owner::Free,
                        name: Identifier::parse("verify").expect("function must parse"),
                    };
                    let prefix = ContractPrefix::<Unit>::new(
                        ModulePath::default(),
                        Identifier::parse("verify").expect("contract must parse"),
                    );
                    let binary = TestBinaryId {
                        package: cargo_target.package,
                        target: cargo_target.name,
                        kind: BinaryKind::Library,
                        runner_id: RunnerBinaryId::parse("witness")
                            .expect("runner ID must parse"),
                    };
                    let tests = names.iter().map(|name| TestId {
                        binary: binary.clone(),
                        name: TestName::parse(&format!("tests::verify::{name}"))
                            .expect("test name must parse"),
                    }).collect::<Vec<_>>();
                    let mut reversed = tests.clone();
                    reversed.reverse();
                    let set = ContractSet::new(function, prefix, reversed)
                        .expect("generated contract set must build");

                    prop_assert_eq!(set.tests().cloned().collect::<Vec<_>>(), tests);
                }
            }
        }

        mod count {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName,
            };
            use proptest::prelude::*;

            const FIRST_SIZE: usize = 1;
            const LAST_SIZE: usize = 12;

            proptest! {
                #[test]
                fn counts_generated_distinct_test_names(
                    names in prop::collection::btree_set("[a-z]{1,8}", FIRST_SIZE..LAST_SIZE),
                ) {
                    let cargo_target = CargoTarget {
                        package: PackageName::parse("witness").expect("package must parse"),
                        name: TargetName::parse("witness").expect("target must parse"),
                        kind: TargetKind::Library,
                    };
                    let function = FunctionKey {
                        target: cargo_target.clone(),
                        module_path: ModulePath::default(),
                        owner: Owner::Free,
                        name: Identifier::parse("verify").expect("function must parse"),
                    };
                    let prefix = ContractPrefix::<Unit>::new(
                        ModulePath::default(),
                        Identifier::parse("verify").expect("function must parse"),
                    );
                    let binary = TestBinaryId {
                        package: cargo_target.package,
                        target: cargo_target.name,
                        kind: BinaryKind::Library,
                        runner_id: RunnerBinaryId::parse("witness")
                            .expect("runner ID must parse"),
                    };
                    let tests = names.iter().map(|name| TestId {
                        binary: binary.clone(),
                        name: TestName::parse(&format!("tests::verify::{name}"))
                            .expect("test name must parse"),
                    }).collect();
                    let set = ContractSet::new(function, prefix, tests)
                        .expect("generated contract set must build");

                    prop_assert_eq!(set.count(), names.len());
                }
            }
        }

        mod class {
            use crate::model::contract::{
                BinaryKind, ClassTag, ContractPrefix, ContractSet, Property, RunnerBinaryId,
                TestBinaryId, TestClass, TestId, TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName,
            };
            use proptest::prelude::*;

            fn set<Class>(name: &str) -> ContractSet<Class>
            where
                Class: ClassTag,
            {
                let target = CargoTarget {
                    package: PackageName::parse("witness").expect("package must parse"),
                    name: TargetName::parse("witness").expect("target must parse"),
                    kind: TargetKind::Library,
                };
                let function = FunctionKey {
                    target: target.clone(),
                    module_path: ModulePath::default(),
                    owner: Owner::Free,
                    name: Identifier::parse(name).expect("function must parse"),
                };
                let prefix = ContractPrefix::<Class>::new(
                    ModulePath::default(),
                    Identifier::parse(name).expect("function must parse"),
                );
                let test = TestId {
                    binary: TestBinaryId {
                        package: target.package,
                        target: target.name,
                        kind: BinaryKind::Library,
                        runner_id: RunnerBinaryId::parse("witness").expect("runner ID must parse"),
                    },
                    name: TestName::parse(&format!("{prefix}::works"))
                        .expect("test name must parse"),
                };
                ContractSet::new(function, prefix, vec![test])
                    .expect("generated contract set must build")
            }

            proptest! {
                #[test]
                fn class_is_independent_of_the_function_name(name in "[a-z]{1,12}") {
                    prop_assert_eq!(set::<Unit>(&name).class(), TestClass::Unit);
                    prop_assert_eq!(set::<Property>(&name).class(), TestClass::Property);
                }
            }
        }

        mod legacy_scope {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName, TraitPath, TypePath,
            };
            use proptest::prelude::{ProptestConfig, prop_assert_eq, proptest};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(16))]

                #[test]
                fn every_generic_argument_projects_to_the_same_legacy_scope(
                    argument in "[A-Za-z][A-Za-z0-9_]{0,15}",
                ) {
                    let target = CargoTarget {
                        package: PackageName::parse("witness")
                            .expect("the package must parse"),
                        name: TargetName::parse("witness")
                            .expect("the target must parse"),
                        kind: TargetKind::Library,
                    };
                    let function = FunctionKey {
                        target: target.clone(),
                        module_path: ModulePath::default(),
                        owner: Owner::Trait {
                            trait_path: TraitPath::parse(&format!("From<{argument}>"))
                                .expect("the generated generic trait must parse"),
                            type_path: TypePath::parse("Error")
                                .expect("the implementing type must parse"),
                        },
                        name: Identifier::parse("from")
                            .expect("the function must parse"),
                    };
                    let prefix = ContractPrefix::<Unit>::for_function(&function)
                        .expect("the generated generic owner must project");
                    let test = TestId {
                        binary: TestBinaryId {
                            package: target.package.clone(),
                            target: target.name,
                            kind: BinaryKind::Library,
                            runner_id: RunnerBinaryId::parse("witness")
                                .expect("the runner ID must parse"),
                        },
                        name: TestName::parse(&format!("{prefix}::works"))
                            .expect("the generated test name must parse"),
                    };
                    let set = ContractSet::new(function, prefix, vec![test])
                        .expect("the generated contract set must build");

                    let projected = set.legacy_scope();

                    prop_assert_eq!(projected, "tests::error::from::from");
                }
            }
        }
    }
}
