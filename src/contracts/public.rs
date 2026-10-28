//! Public contract mapping (ARCHITECTURE Section 8.2).
//!
//! A public function named `try_new` in module `crate::widget` is
//! verified by the tests below `crate::widget::tests::try_new::` and
//! the property tests below `crate::widget::proptests::try_new::`.
//! The mapping is structural: the prefix is built from the target's
//! own validated module path and item name, and the tests are selected
//! from the runner's inventory by exact identity, never by substring.
//!
//! Unit contracts are always required. Property contracts are required
//! when the function accepts a receiver or value parameter and optional
//! when it accepts no explicit runtime input. An optional property
//! contract that exists is still selected and enforced.
//!
//! A required test that the runner lists as ignored is refused for the
//! same reason: the Stage 0.5 spike proved an ignored test never
//! matches, so accepting one would pass a target whose contract never
//! executed.

#![expect(
    clippy::implicit_return,
    reason = "the mapper uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible mapping is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the mapping pipeline from target to contract pair"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "the prefix rendering is a named single-call helper so the refusal stays reviewable"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 8.2 names the public mapping; the mapper keeps the documented spelling"
)]

use crate::contracts::inventory::TestInventory;
use crate::failure::FailureClass;
use crate::model::contract::{
    self, BinaryKind, ClassTag, ContractPrefix, ContractSet, Property, TestClass, TestId, Unit,
};
use crate::model::function::{ExplicitInputs, FunctionKey, TargetFunction, Visibility};
use core::error;
use core::fmt;

/// One failure while mapping a public function's contracts.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the public-mapping refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A caller requested a process contract for an unadmitted function.
    NotEntrypoint {
        /// The rejected function identity.
        qualified: String,
    },
    /// The inventory holds no test for one required class.
    MissingClass {
        /// The target's owner-qualified rendering.
        qualified: String,
        /// The class with no test.
        class: TestClass,
        /// The prefix that selected nothing.
        prefix: String,
    },
    /// No eligible public contract exists in the private target's
    /// Cargo target and logical module.
    EmptyPublicScope {
        /// The target's owner-qualified rendering.
        qualified: String,
        /// The target's logical module path, rendered; empty for the root module.
        module: String,
    },
    /// A required test is listed as ignored, so it would not run.
    IgnoredRequired {
        /// The target's owner-qualified rendering.
        qualified: String,
        /// The ignored test's rendering.
        test: String,
    },
    /// A selected contract contradicts the validated model.
    Model {
        /// The underlying model failure.
        source: contract::Error,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        FailureClass::Contract
    }

    /// The next useful corrective action (IDEA Section 5.8).
    #[inline]
    #[must_use]
    pub const fn remedy(&self) -> &'static str {
        match *self {
            Self::NotEntrypoint { .. } => "select an admitted standard binary entrypoint",
            Self::MissingClass { .. } => "add at least one test below the reported contract prefix",
            Self::EmptyPublicScope { .. } => concat!(
                "if a genuine production entrypoint or public interface reaches the private function ",
                "in a supported production configuration, refactor it so an eligible production public ",
                "contract in the same Cargo target and logical module reaches it; ",
                "remove it only after proving it unreachable through every genuine production entrypoint ",
                "and public interface in every supported production configuration, including other logical modules; ",
                "do not widen private visibility merely for RTI eligibility; ",
                "never add a test-only public API or a direct private-function contract",
            ),
            Self::IgnoredRequired { .. } => {
                "remove the ignore attribute from the required contract test"
            }
            Self::Model { .. } => "correct the test convention the reported contract violates",
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotEntrypoint { qualified } => {
                write!(f, "{qualified} is not an admitted binary entrypoint")
            }
            Self::MissingClass {
                qualified,
                class,
                prefix,
            } => write!(
                f,
                "{qualified} has no {class} contract: no test lies below {prefix}"
            ),
            Self::EmptyPublicScope { qualified, module } => write!(
                f,
                "{qualified} is private and has no eligible public contract in its logical module {module}"
            ),
            Self::IgnoredRequired { qualified, test } => write!(
                f,
                "the required contract test {test} of {qualified} is ignored and would not run"
            ),
            Self::Model { source } => write!(f, "the selected contract is invalid: {source}"),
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
            Self::Model { source } => Some(source),
            Self::NotEntrypoint { .. }
            | Self::MissingClass { .. }
            | Self::EmptyPublicScope { .. }
            | Self::IgnoredRequired { .. } => None,
        }
    }
}

impl From<contract::Error> for Error {
    #[inline]
    fn from(source: contract::Error) -> Self {
        Self::Model { source }
    }
}

/// The non-empty contract sets of one target.
#[expect(
    clippy::exhaustive_enums,
    reason = "a target has a unit contract and either has or does not have an applicable property contract"
)]
#[expect(
    clippy::large_enum_variant,
    reason = "both variants directly own validated contract sets; boxing one class would obscure that closed value shape"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Contracts {
    /// Only the unit class applies to this target.
    UnitOnly {
        /// The target's unit contracts.
        unit: ContractSet<Unit>,
    },
    /// Both unit and property classes apply to this target.
    UnitAndProperty {
        /// The target's unit contracts.
        unit: ContractSet<Unit>,
        /// The target's property contracts.
        property: ContractSet<Property>,
    },
}

impl Contracts {
    /// The target's required unit contracts.
    #[inline]
    #[must_use]
    pub const fn unit(&self) -> &ContractSet<Unit> {
        match self {
            Self::UnitOnly { unit } | Self::UnitAndProperty { unit, .. } => unit,
        }
    }

    /// The target's property contracts, when that class applies.
    #[inline]
    #[must_use]
    pub const fn property(&self) -> Option<&ContractSet<Property>> {
        match self {
            Self::UnitOnly { .. } => None,
            Self::UnitAndProperty { property, .. } => Some(property),
        }
    }
}

/// The contract prefix one public target carries in one class.
///
/// # Errors
///
/// Returns a model refusal when the structured owner cannot project
/// to a bounded test namespace.
#[inline]
pub fn prefix_of<Class>(key: &FunctionKey) -> Result<ContractPrefix<Class>, contract::Error>
where
    Class: ClassTag,
{
    ContractPrefix::for_function(key)
}

/// Maps one public target function onto its applicable contract sets.
///
/// # Errors
///
/// Returns a refusal when the unit class is absent, a required
/// property class is absent, a selected test is ignored, or a selected
/// contract contradicts the validated model.
#[inline]
pub fn map_public(target: &TargetFunction, inventory: &TestInventory) -> Result<Contracts, Error> {
    let unit_prefixes = [prefix_of::<Unit>(target.key())?];
    let unit = class_set::<Unit>(target.key(), &unit_prefixes, inventory)?;
    let property_prefixes = [unit_prefixes[0].for_class::<Property>()];
    match target.explicit_inputs() {
        ExplicitInputs::Present => Ok(Contracts::UnitAndProperty {
            unit,
            property: class_set::<Property>(target.key(), &property_prefixes, inventory)?,
        }),
        ExplicitInputs::None => {
            match class_set_optional::<Property>(target.key(), &property_prefixes, inventory)? {
                Some(property) => Ok(Contracts::UnitAndProperty { unit, property }),
                None => Ok(Contracts::UnitOnly { unit }),
            }
        }
    }
}

/// Maps an admitted binary entrypoint to exact integration unit/property contracts.
///
/// # Errors
/// Refuses an unadmitted target or a missing, ignored, or invalid integration class.
#[inline]
pub fn map_entrypoint(
    target: &TargetFunction,
    inventory: &TestInventory,
) -> Result<Contracts, Error> {
    if target.visibility() != Visibility::BinaryEntrypoint || !target.key().has_entrypoint_shape() {
        return Err(Error::NotEntrypoint {
            qualified: target.key().qualified(),
        });
    }
    Ok(Contracts::UnitAndProperty {
        unit: entrypoint_class::<Unit>(target.key(), inventory)?,
        property: entrypoint_class::<Property>(target.key(), inventory)?,
    })
}

/// One required process-contract class, restricted to its exact integration target.
fn entrypoint_class<Class>(
    key: &FunctionKey,
    inventory: &TestInventory,
) -> Result<ContractSet<Class>, Error>
where
    Class: ClassTag,
{
    let prefix = prefix_of::<Class>(key)?;
    let mut tests = Vec::new();
    for entry in inventory.entries() {
        if entry.id.binary.package != key.target.package
            || entry.id.binary.target != key.target.name
            || entry.id.binary.kind != BinaryKind::Test
            || !prefix.covers(&entry.id.name)
        {
            continue;
        }
        if entry.ignored {
            return Err(Error::IgnoredRequired {
                qualified: key.qualified(),
                test: entry.id.to_string(),
            });
        }
        tests.push(entry.id.clone());
    }
    if tests.is_empty() {
        return Err(Error::MissingClass {
            qualified: key.qualified(),
            class: Class::CLASS,
            prefix: prefix.to_string(),
        });
    }
    ContractSet::new(key.clone(), prefix, tests).map_err(Error::from)
}

/// The contract set one target carries in one class, selected by the
/// given prefixes: one for a public target, and one per public
/// contract in the module for a private target.
///
/// # Errors
///
/// Returns a refusal when no test lies below any prefix, a selected
/// test is ignored, or the set contradicts the validated model.
#[inline]
pub fn class_set<Class>(
    key: &FunctionKey,
    prefixes: &[ContractPrefix<Class>],
    inventory: &TestInventory,
) -> Result<ContractSet<Class>, Error>
where
    Class: ClassTag,
{
    class_set_with(key, prefixes, inventory, ContractSet::union)
}

/// Selects one optional class without representing absence as an
/// empty contract set.
pub(crate) fn class_set_optional<Class>(
    key: &FunctionKey,
    prefixes: &[ContractPrefix<Class>],
    inventory: &TestInventory,
) -> Result<Option<ContractSet<Class>>, Error>
where
    Class: ClassTag,
{
    let selected = selected(key, prefixes, inventory)?;
    if selected.is_empty() {
        return Ok(None);
    }
    ContractSet::union(key.clone(), prefixes.to_vec(), selected)
        .map(Some)
        .map_err(Error::from)
}

/// Selects one class with an injectable set constructor for
/// invariant-boundary tests.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the named seam makes the model-refusal boundary directly testable"
    )
)]
fn class_set_with<Class, Build>(
    key: &FunctionKey,
    prefixes: &[ContractPrefix<Class>],
    inventory: &TestInventory,
    build: Build,
) -> Result<ContractSet<Class>, Error>
where
    Class: ClassTag,
    Build: FnOnce(
        FunctionKey,
        Vec<ContractPrefix<Class>>,
        Vec<TestId>,
    ) -> Result<ContractSet<Class>, contract::Error>,
{
    let selected = selected(key, prefixes, inventory)?;
    if selected.is_empty() {
        return Err(Error::MissingClass {
            qualified: key.qualified(),
            class: Class::CLASS,
            prefix: rendered(prefixes),
        });
    }
    build(key.clone(), prefixes.to_vec(), selected).map_err(Error::from)
}

/// Selects every matching, runnable test without deciding whether an
/// empty selection is required or not applicable.
fn selected<Class>(
    key: &FunctionKey,
    prefixes: &[ContractPrefix<Class>],
    inventory: &TestInventory,
) -> Result<Vec<TestId>, Error>
where
    Class: ClassTag,
{
    let mut selected: Vec<TestId> = Vec::new();
    for entry in inventory.entries() {
        if entry.id.binary.package != key.target.package
            || entry.id.binary.target != key.target.name
        {
            continue;
        }
        if !prefixes.iter().any(|prefix| prefix.covers(&entry.id.name)) {
            continue;
        }
        if entry.ignored {
            return Err(Error::IgnoredRequired {
                qualified: key.qualified(),
                test: entry.id.to_string(),
            });
        }
        selected.push(entry.id.clone());
    }
    Ok(selected)
}

/// The rendered list of one class's prefixes.
fn rendered<Class>(prefixes: &[ContractPrefix<Class>]) -> String
where
    Class: ClassTag,
{
    prefixes
        .iter()
        .map(ContractPrefix::to_string)
        .collect::<Vec<String>>()
        .join(", ")
}

#[cfg(test)]
/// Public-mapping tests: the exact contract sets the convention
/// selects and the refusals that keep a target from running an empty
/// or skipped contract, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    pub(in crate::contracts::public) mod map_entrypoint {
        use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
        use crate::contracts::public::{Error, map_entrypoint};
        use crate::discover::current::test_binary_entrypoint;
        use crate::model::contract::{BinaryKind, ContractSet, TestClass};
        use crate::model::function::{TargetFunction, TargetKind};
        use crate::model::repository::Version;

        pub(in crate::contracts::public) fn target() -> TargetFunction {
            let parsed = test_binary_entrypoint("beta", "beta");
            assert_eq!(parsed.key().target.kind, TargetKind::Binary);
            parsed
        }

        pub(in crate::contracts::public) fn inventory(
            package: &str,
            kind: &str,
            property: bool,
            ignored: bool,
        ) -> TestInventory {
            let id = match kind {
                "lib" => package.to_owned(),
                "bin" => format!("{package}::bin/beta"),
                _ => format!("{package}::beta"),
            };
            let properties = if property {
                r#","proptests::main::observes_inputs":{"ignored":false,"filter-match":{"status":"matches"}}"#
            } else {
                ""
            };
            let count: usize = if property { 2 } else { 1 };
            let document = format!(
                r#"{{"test-count":{count},"rust-suites":{{"{id}":{{
                "package-name":"{package}","binary-id":"{id}","binary-name":"beta","kind":"{kind}",
                "status":"listed","testcases":{{"tests::main::observes_process":{{"ignored":{ignored},"filter-match":{{"status":"matches"}}}}{properties}}}
            }}}}}}"#
            );
            parse(
                &document,
                &Version::parse(SUPPORTED_RUNNER).expect("the pin must parse"),
            )
            .expect("the inventory must validate")
        }

        /// Integration suites varying the provider identity and namespace.
        fn provider_inventory(
            providers: &[(&str, &str, bool)],
            ignored_property: bool,
        ) -> TestInventory {
            let suites = providers.iter().map(|(target, namespace, ignored)| {
                let property_ignored = *ignored || ignored_property;
                format!(r#""beta::{target}":{{"package-name":"beta","binary-id":"beta::{target}","binary-name":"{target}","kind":"test","status":"listed","testcases":{{"tests::{namespace}::unit":{{"ignored":{ignored},"filter-match":{{"status":"matches"}}}},"proptests::{namespace}::property":{{"ignored":{property_ignored},"filter-match":{{"status":"matches"}}}},"tests::unrelated::ignored":{{"ignored":true,"filter-match":{{"status":"matches"}}}},"proptests::unrelated::ignored":{{"ignored":true,"filter-match":{{"status":"matches"}}}}}}}}"#)
            }).collect::<Vec<_>>().join(",");
            let count = providers
                .len()
                .checked_mul(4)
                .expect("fixture count must fit");
            let document = format!(r#"{{"test-count":{count},"rust-suites":{{{suites}}}}}"#);
            parse(
                &document,
                &Version::parse(SUPPORTED_RUNNER).expect("the pin must parse"),
            )
            .expect("provider inventory must validate")
        }

        #[test]
        fn foreign_targets_and_unrelated_prefixes_cannot_supply_contracts() {
            for (target_name, namespace) in
                [("foreign", "main"), ("beta", "other"), ("beta", "mainly")]
            {
                let providers = provider_inventory(&[(target_name, namespace, false)], false);
                assert!(matches!(
                    map_entrypoint(&target(), &providers),
                    Err(Error::MissingClass {
                        class: TestClass::Unit,
                        ..
                    })
                ));
            }
        }

        #[test]
        fn foreign_ignored_providers_do_not_poison_valid_contracts() {
            for namespace in ["main", "other"] {
                let providers = provider_inventory(
                    &[("beta", "main", false), ("foreign", namespace, true)],
                    false,
                );
                let mapped = map_entrypoint(&target(), &providers)
                    .expect("foreign ignored tests must not affect valid providers");
                assert_eq!(mapped.unit().count(), 1);
                assert_eq!(mapped.property().map(ContractSet::count), Some(1));
            }
        }

        #[test]
        fn retains_a_process_prefix_projection_failure() {
            use crate::contracts::public::{entrypoint_class, prefix_of};
            use crate::model::contract::Unit;
            use crate::model::function::{MAX_PATH_COMPONENTS, ModulePath};

            let mut key = target().key().clone();
            key.module_path = ModulePath::parse(&vec!["nested"; MAX_PATH_COMPONENTS].join("::"))
                .expect("the model permits the maximum module depth");
            let source = prefix_of::<Unit>(&key)
                .expect_err("the contract prefix must leave room for a test leaf");
            let observed = entrypoint_class::<Unit>(&key, &inventory("beta", "test", true, false))
                .expect_err("projection failure must propagate");
            assert_eq!(observed, Error::from(source));
        }

        #[test]
        fn ignored_property_provider_refuses_the_process_contract() {
            let providers = provider_inventory(&[("beta", "main", false)], true);
            assert!(
                matches!(map_entrypoint(&target(), &providers), Err(Error::IgnoredRequired { test, .. }) if test.contains("proptests::main::property"))
            );
        }

        #[test]
        fn selects_both_process_classes_without_explicit_rust_inputs() {
            let contracts = map_entrypoint(&target(), &inventory("beta", "test", true, false))
                .expect("both integration classes must map");
            assert_eq!(contracts.unit().count(), 1);
            assert_eq!(contracts.property().map(ContractSet::count), Some(1));
            assert!(
                contracts
                    .unit()
                    .tests()
                    .all(|test| test.binary.kind == BinaryKind::Test)
            );
        }

        #[test]
        fn refuses_foreign_kinds_packages_missing_properties_and_ignored_tests() {
            for (package, kind) in [("beta", "lib"), ("beta", "bin"), ("foreign", "test")] {
                let error = map_entrypoint(&target(), &inventory(package, kind, true, false))
                    .expect_err("foreign providers must not map");
                assert!(matches!(
                    error,
                    Error::MissingClass {
                        class: TestClass::Unit,
                        ..
                    }
                ));
            }
            let error = map_entrypoint(&target(), &inventory("beta", "test", false, false))
                .expect_err("process properties are required");
            assert!(matches!(
                error,
                Error::MissingClass {
                    class: TestClass::Property,
                    ..
                }
            ));
            let ignored_error = map_entrypoint(&target(), &inventory("beta", "test", true, true))
                .expect_err("ignored process tests must refuse");
            assert!(matches!(ignored_error, Error::IgnoredRequired { .. }));
            let ordinary = super::map_public::target("beta", "main");
            assert!(matches!(
                map_entrypoint(&ordinary, &inventory("beta", "test", true, false)),
                Err(Error::NotEntrypoint { .. })
            ));
        }
    }

    mod class_set {
        use crate::contracts::public::{class_set, prefix_of};
        use crate::model::contract::Unit;
        #[test]
        fn retains_the_exact_matching_class() {
            let target = super::map_entrypoint::target();
            let inventory = super::map_entrypoint::inventory("beta", "test", true, false);
            let prefix = prefix_of::<Unit>(target.key()).expect("the prefix must project");
            let contracts =
                class_set(target.key(), &[prefix], &inventory).expect("the class must map");
            assert_eq!(contracts.count(), 1);
            assert!(
                contracts
                    .tests()
                    .all(|test| test.name.to_string() == "tests::main::observes_process")
            );
        }
    }

    mod boundary_contract {
        use crate::contracts::public::Error;
        use crate::failure::FailureClass;
        use crate::model::contract::{self, TestClass};
        use core::error::Error as _;

        #[test]
        fn error_variants_retain_their_class_sources_and_renderings() {
            let errors = [
                Error::NotEntrypoint {
                    qualified: "main".to_owned(),
                },
                Error::MissingClass {
                    qualified: "model::run".to_owned(),
                    class: TestClass::Unit,
                    prefix: "tests::run".to_owned(),
                },
                Error::EmptyPublicScope {
                    qualified: "model::private".to_owned(),
                    module: "model".to_owned(),
                },
                Error::IgnoredRequired {
                    qualified: "model::run".to_owned(),
                    test: "alpha::tests::run::works".to_owned(),
                },
                Error::from(contract::Error::Empty {
                    domain: "contract set",
                }),
            ];
            for (position, error) in errors.into_iter().enumerate() {
                assert_eq!(error.class(), FailureClass::Contract);
                assert_eq!(error.source().is_some(), position == 4);
                assert!(!error.to_string().is_empty());
            }
        }
    }

    mod error {
        use crate::contracts::public::Error;
        fn cases() -> [(Error, &'static str); 5] {
            use crate::model::contract::{self, TestClass};
            [
                (
                    Error::NotEntrypoint {
                        qualified: "main".to_owned(),
                    },
                    "main is not an admitted binary entrypoint",
                ),
                (
                    Error::MissingClass {
                        qualified: "run".to_owned(),
                        class: TestClass::Unit,
                        prefix: "tests::run".to_owned(),
                    },
                    "run has no unit contract: no test lies below tests::run",
                ),
                (
                    Error::EmptyPublicScope {
                        qualified: "run".to_owned(),
                        module: "root".to_owned(),
                    },
                    "run is private and has no eligible public contract in its logical module root",
                ),
                (
                    Error::IgnoredRequired {
                        qualified: "run".to_owned(),
                        test: "tests::run::works".to_owned(),
                    },
                    "the required contract test tests::run::works of run is ignored and would not run",
                ),
                (
                    Error::from(contract::Error::Empty {
                        domain: "contract set",
                    }),
                    "the selected contract is invalid: contract set must not be empty",
                ),
            ]
        }
        mod fmt {
            mod display {
                mod fmt {
                    #[test]
                    fn renders_every_contract_refusal() {
                        for (error, expected) in super::super::super::cases() {
                            assert_eq!(error.to_string(), expected);
                        }
                    }
                }
            }
        }
        #[expect(
            clippy::module_inception,
            reason = "the canonical contract path includes the error module and Error trait"
        )]
        mod error {
            #[expect(
                clippy::module_inception,
                reason = "the canonical contract path includes the Error trait"
            )]
            mod error {
                mod source {
                    use crate::contracts::public::Error;
                    use core::error::Error as _;
                    #[test]
                    fn preserves_only_the_underlying_model_error() {
                        for (error, _) in super::super::super::cases() {
                            match &error {
                                Error::Model { source } => assert_eq!(
                                    error
                                        .source()
                                        .expect("the model source must remain")
                                        .to_string(),
                                    source.to_string()
                                ),
                                Error::NotEntrypoint { .. }
                                | Error::MissingClass { .. }
                                | Error::EmptyPublicScope { .. }
                                | Error::IgnoredRequired { .. } => {
                                    assert!(error.source().is_none());
                                }
                            }
                        }
                    }
                }
            }
        }
        mod remedy {
            use crate::contracts::public::Error;
            use crate::model::contract::{self, TestClass};

            #[test]
            fn gives_every_refusal_its_exact_remedy() {
                let errors = [
                    Error::NotEntrypoint {
                        qualified: "main".to_owned(),
                    },
                    Error::MissingClass {
                        qualified: "model::run".to_owned(),
                        class: TestClass::Unit,
                        prefix: "tests::run".to_owned(),
                    },
                    Error::EmptyPublicScope {
                        qualified: "model::private".to_owned(),
                        module: "model".to_owned(),
                    },
                    Error::IgnoredRequired {
                        qualified: "model::run".to_owned(),
                        test: "alpha::tests::run::works".to_owned(),
                    },
                    Error::from(contract::Error::Empty {
                        domain: "contract set",
                    }),
                ];
                let expected = [
                    "select an admitted standard binary entrypoint",
                    "add at least one test below the reported contract prefix",
                    concat!(
                        "if a genuine production entrypoint or public interface reaches the private function ",
                        "in a supported production configuration, refactor it so an eligible production public ",
                        "contract in the same Cargo target and logical module reaches it; ",
                        "remove it only after proving it unreachable through every genuine production entrypoint ",
                        "and public interface in every supported production configuration, including other logical modules; ",
                        "do not widen private visibility merely for RTI eligibility; ",
                        "never add a test-only public API or a direct private-function contract",
                    ),
                    "remove the ignore attribute from the required contract test",
                    "correct the test convention the reported contract violates",
                ];

                let observed = errors.each_ref().map(Error::remedy);

                assert_eq!(observed, expected);
            }
        }
    }

    mod prefix_of {
        use super::map_public::target;
        use crate::contracts::public::prefix_of;
        use crate::model::contract::{Property, Unit};
        use crate::model::function::{Owner, TypePath};

        #[test]
        fn projects_every_class_from_the_same_structured_owner() {
            let mut key = target("beta", "parse").key().clone();
            key.owner = Owner::Inherent {
                type_path: TypePath::parse("RunId").expect("the owner must parse"),
            };

            let observed = (
                prefix_of::<Unit>(&key)
                    .expect("the unit prefix must project")
                    .to_string(),
                prefix_of::<Property>(&key)
                    .expect("the property prefix must project")
                    .to_string(),
            );

            assert_eq!(
                observed,
                (
                    "tests::run_id::parse".to_owned(),
                    "proptests::run_id::parse".to_owned(),
                )
            );
        }
    }

    mod map_public {
        use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
        use crate::contracts::public::{Contracts, Error, class_set_with, map_public, prefix_of};
        use crate::model::contract::{self, ContractPrefix, ContractSet, Property, TestId, Unit};
        use crate::model::function::{
            CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
            ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName,
            TraitPath, TypePath, Visibility,
        };
        use crate::model::repository::{RepositoryPath, Version};

        /// The checked-in unfiltered inventory of the fixture workspace.
        const LIST_ALL: &str = include_str!("../../fixture-harness/fixtures/nextest/list-all.json");

        /// A zero-input contract whose optional property test is ignored.
        const OPTIONAL_IGNORED: &str = r#"{"test-count":2,"rust-suites":{"alpha":{
            "package-name":"alpha","binary-id":"alpha","binary-name":"alpha","kind":"lib",
            "status":"listed","testcases":{
            "tests::issue_token::preserves_value":{"ignored":false,
              "filter-match":{"status":"matches"}},
            "proptests::issue_token::ignored_probe":{"ignored":true,
              "filter-match":{"status":"mismatch","reason":"ignored"}}}}}}"#;

        /// The parsed fixture inventory.
        fn inventory() -> TestInventory {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            parse(LIST_ALL, &runner).expect("the document must parse")
        }

        /// A public root-module target in the given package.
        pub(super) fn target(package: &str, name: &str) -> TargetFunction {
            target_with_inputs(package, name, ExplicitInputs::Present)
        }

        /// A public root-module target with the given explicit-input shape.
        fn target_with_inputs(
            package: &str,
            name: &str,
            explicit_inputs: ExplicitInputs,
        ) -> TargetFunction {
            let key = FunctionKey {
                target: CargoTarget {
                    package: PackageName::parse(package).expect("the package must parse"),
                    name: TargetName::parse(package).expect("the target must parse"),
                    kind: TargetKind::Library,
                },
                module_path: ModulePath::default(),
                owner: Owner::Free,
                name: Identifier::parse(name).expect("the name must parse"),
            };
            let id = FunctionId {
                key,
                file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                span: SourceRange::new(0, 64).expect("the span must build"),
            };
            TargetFunction::new(
                id,
                Visibility::PublicContract,
                explicit_inputs,
                &CfgActivity::Active,
            )
            .expect("an active function must become a target")
        }

        #[test]
        fn projects_each_structured_owner_to_its_contract_namespace() {
            let free = target("beta", "render").key().clone();
            let mut inherent = target("beta", "new").key().clone();
            inherent.owner = Owner::Inherent {
                type_path: TypePath::parse("RunId").expect("the type path must parse"),
            };
            let mut trait_method = target("beta", "fmt").key().clone();
            trait_method.owner = Owner::Trait {
                trait_path: TraitPath::parse("fmt::Display").expect("the trait path must parse"),
                type_path: TypePath::parse("RunId").expect("the type path must parse"),
            };

            let observed = [free, inherent, trait_method].map(|key| {
                prefix_of::<Unit>(&key)
                    .expect("the structured owner must project")
                    .to_string()
            });

            assert_eq!(
                observed,
                [
                    "tests::render",
                    "tests::run_id::new",
                    "tests::run_id::fmt::display::fmt",
                ],
                "owner-qualified contract prefixes must preserve structured owners"
            );
        }

        #[test]
        fn projects_nested_generic_trait_owners_to_exact_contract_namespaces() {
            let cases = [
                (
                    "TryFrom<Dag<NestedWorkflow<T>>>",
                    "tests::workflow::try_from::dag",
                ),
                (
                    "TryFrom<RawWorkflow<T>>",
                    "tests::workflow::try_from::raw_workflow",
                ),
            ];

            for (trait_path, expected) in cases {
                let mut key = target("beta", "try_from").key().clone();
                key.owner = Owner::Trait {
                    trait_path: TraitPath::parse(trait_path)
                        .expect("the nested trait path must parse"),
                    type_path: TypePath::parse("Workflow")
                        .expect("the implementing type path must parse"),
                };

                let observed = [
                    prefix_of::<Unit>(&key)
                        .expect("the nested unit owner must project")
                        .to_string(),
                    ContractPrefix::<Property>::for_function(&key)
                        .expect("the nested property owner must project")
                        .to_string(),
                ];
                let expected_property = expected.replacen("tests::", "proptests::", 1);

                assert_eq!(observed, [expected.to_owned(), expected_property]);
            }
        }

        #[test]
        fn projects_reference_and_lifetime_arguments_to_distinct_contract_namespaces() {
            let cases = [
                ("TryFrom<Input>", "input"),
                ("TryFrom<&Input>", "shared_ref::input"),
                ("TryFrom<&mut Input>", "mut_ref::input"),
                ("TryFrom<&str>", "shared_ref::str"),
                ("TryFrom<&'a Input>", "shared_ref::input"),
                ("TryFrom<&'static mut Input>", "mut_ref::input"),
                ("TryFrom<&&Input>", "shared_ref::shared_ref::input"),
                ("TryFrom<&mut &Input>", "mut_ref::shared_ref::input"),
                ("TryFrom<Wrapper<&Input>>", "wrapper"),
                ("TryFrom<'a,&Input>", "shared_ref::input"),
            ];
            for (trait_path, suffix) in cases {
                let mut key = target("beta", "try_from").key().clone();
                key.owner = Owner::Trait {
                    trait_path: TraitPath::parse(trait_path)
                        .expect("the reference trait path must parse"),
                    type_path: TypePath::parse("RoutingInput")
                        .expect("the implementing type must parse"),
                };

                assert_eq!(
                    prefix_of::<Unit>(&key)
                        .expect("the unit prefix must project")
                        .to_string(),
                    format!("tests::routing_input::try_from::{suffix}")
                );
                assert_eq!(
                    ContractPrefix::<Property>::for_function(&key)
                        .expect("the property prefix must project")
                        .to_string(),
                    format!("proptests::routing_input::try_from::{suffix}")
                );
            }
        }

        #[test]
        fn selects_both_classes_of_one_public_function() {
            let inventory = inventory();

            let pair =
                map_public(&target("beta", "describe"), &inventory).expect("both classes must map");

            assert_eq!(
                (
                    pair.unit()
                        .tests()
                        .map(TestId::to_string)
                        .collect::<Vec<_>>(),
                    pair.property()
                        .expect("the variable-input target must have properties")
                        .tests()
                        .map(TestId::to_string)
                        .collect::<Vec<_>>()
                ),
                (
                    vec!["beta::tests::describe::one_is_small".to_owned()],
                    vec!["beta::proptests::describe::classification_is_total".to_owned()]
                )
            );
        }

        #[test]
        fn represents_unit_only_without_an_empty_property_set() {
            let complete = map_public(&target("beta", "describe"), &inventory())
                .expect("both classes must map");
            let contracts = Contracts::UnitOnly {
                unit: complete.unit().clone(),
            };

            assert_eq!(contracts.unit().count(), 1);
            assert_eq!(contracts.property(), None);
        }

        #[test]
        fn refuses_a_contract_whose_test_is_ignored() {
            let inventory = inventory();

            let error = map_public(&target("alpha", "double_until"), &inventory)
                .expect_err("an ignored contract test must refuse");

            assert!(
                error.to_string().contains("ignored_probe"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn selects_only_the_targets_own_package() {
            let inventory = inventory();

            let pair =
                map_public(&target("beta", "describe"), &inventory).expect("both classes must map");

            let packages: Vec<String> = pair
                .unit()
                .tests()
                .map(|test| test.binary.package.to_string())
                .collect();

            assert_eq!(packages, vec!["beta".to_owned()]);
        }

        #[test]
        fn refuses_a_public_function_with_no_property_class() {
            let inventory = inventory();

            let error = map_public(&target("alpha", "issue_token"), &inventory)
                .expect_err("a missing class must refuse");

            assert!(
                error.to_string().contains("no property contract"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn accepts_unit_only_for_a_function_without_explicit_inputs() {
            let contracts = map_public(
                &target_with_inputs("alpha", "issue_token", ExplicitInputs::None),
                &inventory(),
            )
            .expect("a zero-input target does not require a property class");

            assert!(matches!(contracts, Contracts::UnitOnly { .. }));
            assert_eq!(contracts.property(), None);
        }

        #[test]
        fn retains_optional_properties_when_they_exist() {
            let contracts = map_public(
                &target_with_inputs("beta", "describe", ExplicitInputs::None),
                &inventory(),
            )
            .expect("an authored optional property contract must map");

            assert!(matches!(contracts, Contracts::UnitAndProperty { .. }));
            assert_eq!(
                contracts.property().map(ContractSet::<Property>::count),
                Some(1)
            );
        }

        #[test]
        fn refuses_an_ignored_optional_property_when_authored() {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            let inventory = parse(OPTIONAL_IGNORED, &runner).expect("the inventory must parse");

            let error = map_public(
                &target_with_inputs("alpha", "issue_token", ExplicitInputs::None),
                &inventory,
            )
            .expect_err("an authored optional property cannot be ignored");

            assert!(matches!(error, Error::IgnoredRequired { .. }));
        }

        #[test]
        fn refuses_a_public_function_with_no_unit_class() {
            let inventory = inventory();

            let error = map_public(&target("alpha", "absent_function"), &inventory)
                .expect_err("a missing class must refuse");

            assert!(
                error.to_string().contains("no unit contract"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_owner_that_cannot_project_to_a_contract_prefix() {
            let owner = format!("{}a", "aA".repeat(127));
            let key = FunctionKey {
                target: CargoTarget {
                    package: PackageName::parse("beta").expect("the package must parse"),
                    name: TargetName::parse("beta").expect("the target must parse"),
                    kind: TargetKind::Library,
                },
                module_path: ModulePath::default(),
                owner: Owner::Inherent {
                    type_path: TypePath::parse(&owner).expect("the source path must parse"),
                },
                name: Identifier::parse("parse").expect("the name must parse"),
            };
            let target = TargetFunction::new(
                FunctionId {
                    key,
                    file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                    span: SourceRange::new(0, 64).expect("the span must build"),
                },
                Visibility::PublicContract,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("the active function must become a target");

            let error =
                map_public(&target, &inventory()).expect_err("the unprojectable owner must refuse");

            assert!(matches!(error, Error::Model { .. }));
        }

        #[test]
        fn names_the_prefix_that_selected_nothing() {
            let inventory = inventory();

            let error = map_public(&target("alpha", "absent_function"), &inventory)
                .expect_err("a missing class must refuse");

            assert!(
                error.to_string().contains("tests::absent_function"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn retains_a_contract_set_model_failure() {
            let inventory = inventory();
            let target = target("beta", "describe");
            let prefix = prefix_of::<Unit>(target.key()).expect("the prefix must project");
            let refuse = |_key, _prefix, _tests| {
                Err(contract::Error::Empty {
                    domain: "injected contract set",
                })
            };

            let error = class_set_with(target.key(), &[prefix], &inventory, refuse)
                .expect_err("a set-construction failure must propagate");

            assert!(matches!(error, Error::Model { .. }));
        }
    }

    mod ignored_required {
        use crate::contracts::inventory::{SUPPORTED_RUNNER, parse};
        use crate::contracts::public::map_public;
        use crate::failure::FailureClass;
        use crate::model::function::{
            CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
            ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName,
            Visibility,
        };
        use crate::model::repository::{RepositoryPath, Version};

        /// An inventory whose only unit test is ignored.
        const IGNORED_ONLY: &str = r#"{"test-count":2,"rust-suites":{"alpha":{
            "package-name":"alpha","binary-id":"alpha","binary-name":"alpha","kind":"lib",
            "status":"listed","testcases":{
            "tests::double::doubles_two":{"ignored":true,
              "filter-match":{"status":"mismatch","reason":"ignored"}},
            "proptests::double::holds":{"ignored":false,
              "filter-match":{"status":"matches"}}}}}}"#;

        /// The `alpha::double` target.
        fn target() -> TargetFunction {
            let key = FunctionKey {
                target: CargoTarget {
                    package: PackageName::parse("alpha").expect("the package must parse"),
                    name: TargetName::parse("alpha").expect("the target must parse"),
                    kind: TargetKind::Library,
                },
                module_path: ModulePath::default(),
                owner: Owner::Free,
                name: Identifier::parse("double").expect("the name must parse"),
            };
            let id = FunctionId {
                key,
                file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                span: SourceRange::new(0, 64).expect("the span must build"),
            };
            TargetFunction::new(
                id,
                Visibility::PublicContract,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("an active function must become a target")
        }

        #[test]
        fn refuses_a_required_test_that_is_ignored() {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            let inventory = parse(IGNORED_ONLY, &runner).expect("the document must parse");

            let error = map_public(&target(), &inventory).expect_err("an ignored test must refuse");

            assert!(
                error.to_string().contains("is ignored and would not run"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn reports_a_contract_failure_class() {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            let inventory = parse(IGNORED_ONLY, &runner).expect("the document must parse");

            let error = map_public(&target(), &inventory).expect_err("an ignored test must refuse");

            assert_eq!(error.class(), FailureClass::Contract);
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "generated values and fixed fixture identities must satisfy their constructors"
)]
mod proptests {
    mod class_set {
        use crate::contracts::public::tests::map_entrypoint::{inventory, target};
        use crate::contracts::public::{Error, class_set, prefix_of};
        use crate::model::contract::{TestClass, Unit};
        use proptest::prelude::*;
        proptest! {
            #[test]
            fn selects_only_usable_generated_unit_providers(own_package in any::<bool>(), ignored in any::<bool>(), property in any::<bool>()) {
                let target = target();
                let prefix = prefix_of::<Unit>(target.key()).expect("the prefix must project");
                let inventory = inventory(if own_package { "beta" } else { "foreign" }, "test", property, ignored);
                let result = class_set(target.key(), &[prefix], &inventory);
                if !own_package { prop_assert!(matches!(result, Err(Error::MissingClass { class: TestClass::Unit, .. })), "foreign providers cannot satisfy a unit contract"); }
                else if ignored { prop_assert!(matches!(result, Err(Error::IgnoredRequired { .. })), "ignored providers must refuse"); }
                else { prop_assert_eq!(result.expect("the unit provider must map").count(), 1); }
            }
        }
    }
    use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier, ModulePath,
        Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::{RepositoryPath, Version};

    const LIST_ALL: &str = include_str!("../../fixture-harness/fixtures/nextest/list-all.json");
    const OPTIONAL_IGNORED: &str = r#"{"test-count":2,"rust-suites":{"alpha":{
        "package-name":"alpha","binary-id":"alpha","binary-name":"alpha","kind":"lib",
        "status":"listed","testcases":{
        "tests::issue_token::preserves_value":{"ignored":false,
          "filter-match":{"status":"matches"}},
        "proptests::issue_token::ignored_probe":{"ignored":true,
          "filter-match":{"status":"mismatch","reason":"ignored"}}}}}}"#;

    fn inventory() -> TestInventory {
        let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
        parse(LIST_ALL, &runner).expect("the inventory must parse")
    }

    fn optional_ignored() -> TestInventory {
        let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
        parse(OPTIONAL_IGNORED, &runner).expect("the optional inventory must parse")
    }

    fn target(package: &str, name: &str, inputs: ExplicitInputs) -> TargetFunction {
        let key = FunctionKey {
            target: CargoTarget {
                package: PackageName::parse(package).expect("the package must parse"),
                name: TargetName::parse(package).expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner: Owner::Free,
            name: Identifier::parse(name).expect("the function name must parse"),
        };
        target_from_key(key, inputs)
    }

    fn target_from_key(key: FunctionKey, inputs: ExplicitInputs) -> TargetFunction {
        TargetFunction::new(
            FunctionId {
                key,
                file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                span: SourceRange::new(0, 64).expect("the span must build"),
            },
            Visibility::PublicContract,
            inputs,
            &CfgActivity::Active,
        )
        .expect("the active function must become a target")
    }

    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::contracts::public::Error;
                    use proptest::prelude::*;
                    proptest! {
                        #[test]
                        fn renders_generated_contract_failures(error in super::super::super::remedy::errors()) {
                            let expected = match &error {
                                Error::NotEntrypoint { qualified } => format!("{qualified} is not an admitted binary entrypoint"),
                                Error::MissingClass { qualified, class, prefix } => format!("{qualified} has no {class} contract: no test lies below {prefix}"),
                                Error::EmptyPublicScope { qualified, module } => format!("{qualified} is private and has no eligible public contract in its logical module {module}"),
                                Error::IgnoredRequired { qualified, test } => format!("the required contract test {test} of {qualified} is ignored and would not run"),
                                Error::Model { source } => format!("the selected contract is invalid: {source}"),
                            };
                            prop_assert_eq!(error.to_string(), expected);
                        }
                    }
                }
            }
        }
        #[expect(
            clippy::module_inception,
            reason = "canonical Error trait contract namespace"
        )]
        mod error {
            #[expect(
                clippy::module_inception,
                reason = "canonical Error trait contract namespace"
            )]
            mod error {
                mod source {
                    use crate::contracts::public::Error;
                    use core::error::Error as _;
                    use proptest::prelude::*;
                    proptest! {
                        #[test]
                        fn retains_generated_model_sources(error in super::super::super::remedy::errors()) {
                            let expected = match &error {
                                Error::Model { source } => Some(source.to_string()),
                                Error::NotEntrypoint { .. } | Error::MissingClass { .. } | Error::EmptyPublicScope { .. } | Error::IgnoredRequired { .. } => None,
                            };
                            prop_assert_eq!(error.source().map(ToString::to_string), expected);
                        }
                    }
                }
            }
        }
        mod remedy {
            use crate::contracts::public::Error;
            use crate::model::contract::{self, TestClass};
            use proptest::prelude::*;

            pub(super) fn errors() -> impl Strategy<Value = Error> {
                prop_oneof![
                    any::<String>().prop_map(|qualified| Error::NotEntrypoint { qualified }),
                    (
                        any::<String>(),
                        prop_oneof![Just(TestClass::Unit), Just(TestClass::Property)],
                        any::<String>(),
                    )
                        .prop_map(|(qualified, class, prefix)| {
                            Error::MissingClass {
                                qualified,
                                class,
                                prefix,
                            }
                        }),
                    (any::<String>(), any::<String>()).prop_map(|(qualified, module)| {
                        Error::EmptyPublicScope { qualified, module }
                    }),
                    (any::<String>(), any::<String>())
                        .prop_map(|(qualified, test)| Error::IgnoredRequired { qualified, test }),
                    prop_oneof![
                        Just(contract::Error::Empty {
                            domain: "generated contract",
                        }),
                        any::<String>().prop_map(|detail| contract::Error::Malformed {
                            domain: "generated contract",
                            detail,
                        }),
                    ]
                    .prop_map(Error::from),
                ]
            }

            fn expected(error: &Error) -> &'static str {
                match error {
                    Error::NotEntrypoint { .. } => "select an admitted standard binary entrypoint",
                    Error::MissingClass { .. } => {
                        "add at least one test below the reported contract prefix"
                    }
                    Error::EmptyPublicScope { .. } => concat!(
                        "if a genuine production entrypoint or public interface reaches the private function ",
                        "in a supported production configuration, refactor it so an eligible production public ",
                        "contract in the same Cargo target and logical module reaches it; ",
                        "remove it only after proving it unreachable through every genuine production entrypoint ",
                        "and public interface in every supported production configuration, including other logical modules; ",
                        "do not widen private visibility merely for RTI eligibility; ",
                        "never add a test-only public API or a direct private-function contract",
                    ),
                    Error::IgnoredRequired { .. } => {
                        "remove the ignore attribute from the required contract test"
                    }
                    Error::Model { .. } => {
                        "correct the test convention the reported contract violates"
                    }
                }
            }

            proptest! {
                #[test]
                fn maps_every_generated_refusal_to_its_exact_remedy(error in errors()) {
                    let expected = expected(&error);

                    let observed = error.remedy();

                    prop_assert_eq!(observed, expected);
                }
            }
        }
    }

    mod prefix_of {
        use super::target;
        use crate::contracts::public::prefix_of;
        use crate::model::contract::{Property, Unit};
        use crate::model::function::{ExplicitInputs, Owner, TypePath};
        use proptest::prelude::{ProptestConfig, prop_assert, prop_assert_eq, proptest};

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn every_owner_projects_identically_across_classes(
                owner in "[A-Z][A-Za-z0-9]{0,15}"
            ) {
                let mut key = target("beta", "parse", ExplicitInputs::Present)
                    .key()
                    .clone();
                key.owner = Owner::Inherent {
                    type_path: TypePath::parse(&owner)
                        .expect("the generated owner must parse"),
                };

                let unit = prefix_of::<Unit>(&key)
                    .expect("the unit prefix must project")
                    .to_string();
                let property = prefix_of::<Property>(&key)
                    .expect("the property prefix must project")
                    .to_string();

                prop_assert!(unit.ends_with("::parse"));
                prop_assert!(property.ends_with("::parse"));
                prop_assert_eq!(
                    unit.strip_prefix("tests::"),
                    property.strip_prefix("proptests::")
                );
            }
        }
    }

    mod map_entrypoint {
        use crate::contracts::public::tests::map_entrypoint::{inventory, target};
        use crate::contracts::public::{Error, map_entrypoint};
        use crate::model::contract::{ContractSet, TestClass};
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn maps_generated_process_provider_states(
                suffix in "[a-z]{1,8}", own_package in any::<bool>(),
                integration in any::<bool>(), property in any::<bool>(), ignored in any::<bool>(),
            ) {
                let package = if own_package { "beta".to_owned() } else { format!("foreign_{suffix}") };
                let kind = if integration { "test" } else { "bin" };
                let result = map_entrypoint(&target(), &inventory(&package, kind, property, ignored));
                if !own_package || !integration {
                    prop_assert!(matches!(result, Err(Error::MissingClass { class: TestClass::Unit, .. })), "foreign providers leave units missing");
                } else if ignored {
                    prop_assert!(matches!(result, Err(Error::IgnoredRequired { .. })), "ignored units refuse");
                } else if !property {
                    prop_assert!(matches!(result, Err(Error::MissingClass { class: TestClass::Property, .. })), "properties are required");
                } else {
                    let contracts = result.expect("both classes must map");
                    prop_assert_eq!(contracts.unit().count(), 1);
                    prop_assert_eq!(contracts.property().map(ContractSet::count), Some(1));
                }
            }
        }
    }

    mod map_public {
        use super::{inventory, optional_ignored, target};
        use crate::contracts::public::{Contracts, map_public};
        use crate::model::function::{ExplicitInputs, FunctionKey, Owner, TypePath};
        use proptest::prelude::{ProptestConfig, any, prop_assert, proptest};

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn every_input_shape_retains_exactly_its_applicable_classes(variable in any::<bool>()) {
                let inputs = if variable {
                    ExplicitInputs::Present
                } else {
                    ExplicitInputs::None
                };

                let described = map_public(&target("beta", "describe", inputs), &inventory())
                    .expect("the authored classes must map");
                let zero_input = map_public(
                    &target("alpha", "issue_token", ExplicitInputs::None),
                    &inventory(),
                )
                .expect("the absent optional property must be not applicable");
                let missing = map_public(
                    &target("alpha", "absent_function", ExplicitInputs::Present),
                    &inventory(),
                );
                let ignored = map_public(
                    &target("alpha", "double_until", ExplicitInputs::Present),
                    &inventory(),
                );
                let missing_property = map_public(
                    &target("alpha", "issue_token", ExplicitInputs::Present),
                    &inventory(),
                );
                let ignored_optional = map_public(
                    &target("alpha", "issue_token", ExplicitInputs::None),
                    &optional_ignored(),
                );
                let owner = format!("{}a", "aA".repeat(127));
                let base = target("beta", "parse", ExplicitInputs::Present);
                let unprojectable_key = FunctionKey {
                    owner: Owner::Inherent {
                        type_path: TypePath::parse(&owner).expect("the source owner must parse"),
                    },
                    ..base.key().clone()
                };
                let unprojectable_target = super::target_from_key(
                    unprojectable_key,
                    ExplicitInputs::Present,
                );
                let unprojectable = map_public(&unprojectable_target, &inventory());

                prop_assert!(
                    matches!(described, Contracts::UnitAndProperty { .. }),
                    "described contracts must retain both classes"
                );
                prop_assert!(
                    matches!(zero_input, Contracts::UnitOnly { .. }),
                    "zero-input contracts must omit an absent property class"
                );
                prop_assert!(missing.is_err());
                prop_assert!(ignored.is_err());
                prop_assert!(missing_property.is_err());
                prop_assert!(ignored_optional.is_err());
                prop_assert!(unprojectable.is_err());
            }
        }
    }
}
