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
    Error as FunctionError, FunctionKey, Identifier, ModulePath, PackageName, TargetName,
};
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
            contract,
            class: PhantomData,
        }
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
        if components.next() != Some(&self.contract) {
            return false;
        }
        components.next().is_some()
    }
}

impl<Class: ClassTag> fmt::Display for ContractPrefix<Class> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.module_path.is_root() {
            write!(f, "{}::", self.module_path)?;
        }
        write!(f, "{}::{}", Class::CLASS.module_name(), self.contract)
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
/// A public target is scoped by exactly one contract prefix — its own
/// name. A private target is scoped by every public contract prefix in
/// its module (ARCHITECTURE Section 8.3), so the scope is a non-empty
/// ordered set of prefixes rather than a single one, and a test must
/// lie below at least one of them.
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
fn rendered_scope<Class>(scope: &BTreeSet<ContractPrefix<Class>>) -> String
where
    Class: ClassTag,
{
    scope
        .iter()
        .map(ContractPrefix::to_string)
        .collect::<Vec<String>>()
        .join(", ")
}

/// Contract-identity tests grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::single_call_fn,
    reason = "each fixture helper names one contract component so the group bodies read as their contract"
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

    /// The `Error` rendering contract.
    mod error_display {
        use crate::model::contract::Error;
        use crate::model::function::Error as FunctionError;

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
    }

    /// The `Error::source` contract.
    mod error_source {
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

    /// The `TestClass` rendering contract.
    mod test_class_display {
        use crate::model::contract::TestClass;

        #[test]
        fn renders_every_class_as_its_name() {
            assert_eq!(
                [TestClass::Unit, TestClass::Property].map(|class| class.to_string()),
                ["unit".to_owned(), "property".to_owned()]
            );
        }
    }

    /// The `BinaryKind::name` contract.
    mod binary_kind_name {
        use crate::model::contract::BinaryKind;

        #[test]
        fn names_every_binary_kind() {
            assert_eq!(
                [BinaryKind::Library, BinaryKind::Binary, BinaryKind::Test].map(BinaryKind::name),
                ["lib", "bin", "test"]
            );
        }
    }

    /// The `RunnerBinaryId::parse` contract.
    mod runner_binary_id_parse {
        use crate::model::contract::{Error, MAX_BINARY_ID_BYTES, RunnerBinaryId};

        #[test]
        fn accepts_a_separated_identifier() {
            let id = RunnerBinaryId::parse("rust-test-isolator::bin_main")
                .expect("a separated ID must parse");
            assert_eq!(id.text(), "rust-test-isolator::bin_main");
        }

        #[test]
        fn renders_back_to_the_parsed_text() {
            let id = RunnerBinaryId::parse("rust-test-isolator").expect("the fixture ID parses");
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

    /// The `TestName` rendering contract.
    mod test_name_display {
        use super::{RefusingWriter, test_name};
        use core::fmt::{self, Write as _};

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

    /// The `ContractPrefix::class` contract.
    mod contract_prefix_class {
        use super::prefix;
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

        #[test]
        fn reports_the_public_contract_name() {
            assert_eq!(
                prefix::<Unit>("model", "try_new").contract().text(),
                "try_new"
            );
        }
    }

    /// The `TestName::parse` contract.
    mod test_name_parse {
        use crate::model::contract::{Error, MAX_NAME_COMPONENTS, TestName};
        use crate::model::function::Error as FunctionError;

        #[test]
        fn parses_a_qualified_name_and_renders_it_back() {
            let parsed =
                TestName::parse("tests::try_new::rejects_empty").expect("a qualified name parses");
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
        #[should_panic(expected = "one contract owns exactly one test-name leaf")]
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

    /// The `ContractPrefix` rendering contract.
    mod contract_prefix_display {
        use super::prefix;
        use crate::model::contract::{Property, Unit};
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
    }

    /// The `ContractSet::new` contract.
    mod contract_set_new {
        use super::{key, prefix, test};
        use crate::model::contract::{
            ContractSet, Error, MAX_CONTRACT_TESTS, TestClass, TestId, Unit,
        };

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
        fn reports_its_prefixes_in_canonical_order() {
            let set = ContractSet::union(
                key("model", "private"),
                vec![
                    prefix::<Unit>("model", "zeta"),
                    prefix::<Unit>("model", "alpha"),
                ],
                vec![
                    test("model::tests::zeta::works"),
                    test("model::tests::alpha::works"),
                ],
            )
            .expect("the union must build");

            assert_eq!(
                set.prefixes().map(ToString::to_string).collect::<Vec<_>>(),
                vec![
                    "model::tests::alpha".to_owned(),
                    "model::tests::zeta".to_owned()
                ]
            );
        }

        #[test]
        fn rejects_an_empty_contract_scope() {
            assert_eq!(
                ContractSet::<Unit>::union(
                    key("model", "private"),
                    Vec::new(),
                    vec![test("model::tests::try_new::works")],
                ),
                Err(Error::Empty {
                    domain: "contract scope"
                })
            );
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
}
