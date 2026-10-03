//! Private contract mapping (ARCHITECTURE Section 8.3).
//!
//! A private function has no contract module of its own. The
//! convention never invents `tests::<private_name>`: the mapper finds
//! eligible public contracts in the same Cargo target and logical
//! module, then scopes the private target to their union.
//! Default tasks combine the applicable unit and property sets;
//! coverage and mutation enforce each applicable class independently.
//!
//! An empty eligible public scope is a contract failure, not an empty
//! run: no eligible public provider exists in the target's logical
//! module. That structural refusal does not prove that the private
//! behavior is unreachable through a genuine production entrypoint
//! or public interface in any supported production configuration.
//!
//! The mapping proves convention scope and nothing more. Default mode
//! makes no dynamic-reachability claim about a private function; only
//! coverage and mutation observations can supply that proof (IDEA
//! Section 5.3).

#![expect(
    clippy::implicit_return,
    reason = "the mapper uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible mapping is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 8.3 names the private mapping; the mapper keeps the documented spelling"
)]

use crate::contracts::inventory::TestInventory;
use crate::contracts::public::{Contracts, Error, class_set, class_set_optional, prefix_of};
use crate::model::contract::{ContractPrefix, Property, Unit};
use crate::model::function::{ExplicitInputs, FunctionKey, TargetFunction, Visibility};

/// Maps one private target function onto the eligible public contracts
/// of its own Cargo target and logical module.
///
/// `module` may contain functions from other Cargo targets and logical
/// modules. Only [`Visibility::PublicContract`] entries with the target's
/// Cargo target and module path become scope; the private target never
/// scopes itself.
///
/// # Errors
///
/// Returns a refusal when no eligible public contract exists, a required
/// scoped class has no test, a selected test is ignored, or the selected
/// scope contradicts the validated model.
#[inline]
pub fn map_private(
    target: &TargetFunction,
    module: &[(FunctionKey, Visibility, ExplicitInputs)],
    inventory: &TestInventory,
) -> Result<Contracts, Error> {
    let key = target.key();
    let public = scope(key, module)?;
    let unit_prefixes = public
        .iter()
        .map(|contract| prefix_of(contract.0))
        .collect::<Result<Vec<_>, _>>()?;
    let property_prefixes = unit_prefixes
        .iter()
        .map(ContractPrefix::for_class::<Property>)
        .collect::<Vec<_>>();
    let unit_contracts = class_set::<Unit>(key, &unit_prefixes, inventory)?;
    if public
        .iter()
        .any(|contract| contract.1 == ExplicitInputs::Present)
    {
        return Ok(Contracts::UnitAndProperty {
            unit: unit_contracts,
            property: class_set::<Property>(key, &property_prefixes, inventory)?,
        });
    }
    match class_set_optional::<Property>(key, &property_prefixes, inventory)? {
        Some(optional_property) => Ok(Contracts::UnitAndProperty {
            unit: unit_contracts,
            property: optional_property,
        }),
        None => Ok(Contracts::UnitOnly {
            unit: unit_contracts,
        }),
    }
}

/// The eligible public provider keys and explicit-input classifications
/// for one private target's Cargo target and logical module.
///
/// # Errors
///
/// Returns [`Error::EmptyPublicScope`] when no eligible public contract
/// exists.
#[expect(
    clippy::single_call_fn,
    reason = "the named scope constructor isolates the fail-closed empty-scope rule"
)]
fn scope<'module>(
    key: &FunctionKey,
    module: &'module [(FunctionKey, Visibility, ExplicitInputs)],
) -> Result<Vec<(&'module FunctionKey, ExplicitInputs)>, Error> {
    let contracts: Vec<(&FunctionKey, ExplicitInputs)> = module
        .iter()
        .filter(|entry| {
            entry.1 == Visibility::PublicContract
                && entry.0.target == key.target
                && entry.0.module_path == key.module_path
                && entry.0 != *key
        })
        .map(|entry| (&entry.0, entry.2))
        .collect();
    if contracts.is_empty() {
        return Err(Error::EmptyPublicScope {
            qualified: key.qualified(),
            module: key.module_path.to_string(),
        });
    }
    Ok(contracts)
}

#[cfg(test)]
/// Private-mapping tests: the public scope a private target inherits
/// and the refusals that keep it from being verified by nothing,
/// grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    mod map_private {
        use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
        use crate::contracts::private::map_private;
        use crate::contracts::public::{Contracts, Error};
        use crate::model::contract::TestId;
        use crate::model::function::{
            CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
            ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName,
            TraitPath, TypePath, Visibility,
        };
        use crate::model::repository::{RepositoryPath, Version};

        /// The checked-in unfiltered inventory of the fixture workspace.
        const LIST_ALL: &str = include_str!("../../fixture-harness/fixtures/nextest/list-all.json");

        /// An all-zero-input public scope with an ignored optional property.
        const OPTIONAL_IGNORED: &str = r#"{"test-count":2,"rust-suites":{"alpha":{
            "package-name":"alpha","binary-id":"alpha","binary-name":"alpha","kind":"lib",
            "status":"listed","testcases":{
            "tests::issue_token::preserves_value":{"ignored":false,
              "filter-match":{"status":"matches"}},
            "proptests::issue_token::ignored_probe":{"ignored":true,
              "filter-match":{"status":"mismatch","reason":"ignored"}}}}}}"#;

        /// The natural unit and property contracts for raw workflow admission.
        const RAW_WORKFLOW_ADMISSION: &str = r#"{"test-count":2,"rust-suites":{"beta":{
            "package-name":"beta","binary-id":"beta","binary-name":"beta","kind":"lib",
            "status":"listed","testcases":{
            "workflow::admission::tests::workflow::try_from::raw_workflow::admits":{
              "ignored":false,"filter-match":{"status":"matches"}},
            "workflow::admission::proptests::workflow::try_from::raw_workflow::admits_every":{
              "ignored":false,"filter-match":{"status":"matches"}}}}}}"#;

        /// The parsed fixture inventory.
        fn inventory() -> TestInventory {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            parse(LIST_ALL, &runner).expect("the document must parse")
        }

        /// A root-module function key in the given package.
        fn key_in(package: &str, name: &str) -> FunctionKey {
            FunctionKey {
                target: CargoTarget {
                    package: PackageName::parse(package).expect("the package must parse"),
                    name: TargetName::parse(package).expect("the target must parse"),
                    kind: TargetKind::Library,
                },
                module_path: ModulePath::default(),
                owner: Owner::Free,
                name: Identifier::parse(name).expect("the name must parse"),
            }
        }

        /// A root-module function key in the `beta` package, whose
        /// public contract carries both classes.
        fn key(name: &str) -> FunctionKey {
            key_in("beta", name)
        }

        /// The private target `is_large`.
        fn target() -> TargetFunction {
            let id = FunctionId {
                key: key("is_large"),
                file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                span: SourceRange::new(0, 32).expect("the span must build"),
            };
            TargetFunction::new(
                id,
                Visibility::PrivateImplementation,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("an active function must become a target")
        }

        /// The `alpha` module: one public contract plus the private
        /// target itself.
        fn module() -> Vec<(FunctionKey, Visibility, ExplicitInputs)> {
            vec![
                (
                    key("describe"),
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
                (
                    key("is_large"),
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ]
        }

        #[test]
        fn scopes_a_private_target_to_its_modules_public_contracts() {
            let inventory = inventory();

            let pair =
                map_private(&target(), &module(), &inventory).expect("the public scope must map");

            assert_eq!(
                pair.unit()
                    .tests()
                    .map(TestId::to_string)
                    .collect::<Vec<_>>(),
                vec!["beta::tests::describe::one_is_small".to_owned()]
            );
        }

        #[test]
        fn records_every_scoping_prefix() {
            let inventory = inventory();

            let pair =
                map_private(&target(), &module(), &inventory).expect("the public scope must map");

            assert_eq!(pair.unit().scope(), "tests::describe");
        }

        #[test]
        fn scopes_private_helpers_to_a_nested_trait_contract_in_the_same_module() {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            let inventory = parse(RAW_WORKFLOW_ADMISSION, &runner)
                .expect("the nested trait inventory must parse");
            let module_path = ModulePath::parse("workflow::admission")
                .expect("the source module path must parse");
            let public = FunctionKey {
                module_path: module_path.clone(),
                owner: Owner::Trait {
                    trait_path: TraitPath::parse("TryFrom<RawWorkflow<T>>")
                        .expect("the nested trait path must parse"),
                    type_path: TypePath::parse("Workflow")
                        .expect("the implementing type must parse"),
                },
                name: Identifier::parse("try_from").expect("the method name must parse"),
                ..key("try_from")
            };
            let private_key = FunctionKey {
                module_path,
                ..key("recover")
            };
            let private = TargetFunction::new(
                FunctionId {
                    key: private_key.clone(),
                    file: RepositoryPath::parse("src/workflow/admission.rs")
                        .expect("the source path must parse"),
                    span: SourceRange::new(0, 32).expect("the span must build"),
                },
                Visibility::PrivateImplementation,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("an active private helper must become a target");
            let module = vec![
                (public, Visibility::PublicContract, ExplicitInputs::Present),
                (
                    private_key,
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ];

            let contracts = map_private(&private, &module, &inventory)
                .expect("the nested trait contract must scope the helper");

            assert_eq!(
                contracts.unit().scope(),
                "workflow::admission::tests::workflow::try_from::raw_workflow"
            );
            assert_eq!(
                contracts
                    .property()
                    .expect("an input-bearing contract requires properties")
                    .scope(),
                "workflow::admission::proptests::workflow::try_from::raw_workflow"
            );
        }

        #[test]
        fn never_scopes_a_private_target_to_its_own_name() {
            let inventory = inventory();

            let pair =
                map_private(&target(), &module(), &inventory).expect("the public scope must map");

            assert!(
                !pair.unit().scope().contains("is_large"),
                "a private name is never a contract module: {}",
                pair.unit().scope()
            );
        }

        #[test]
        fn refuses_a_module_with_no_public_contract() {
            let inventory = inventory();
            let private_only = vec![(
                key("is_large"),
                Visibility::PrivateImplementation,
                ExplicitInputs::Present,
            )];

            let error = map_private(&target(), &private_only, &inventory)
                .expect_err("an empty public scope must refuse");

            assert_eq!(
                error.to_string(),
                "is_large is private and has no eligible public contract in its logical module "
            );
        }

        #[test]
        fn refuses_a_public_scope_that_cannot_project() {
            let owner = format!("{}a", "aA".repeat(127));
            let public = FunctionKey {
                owner: Owner::Inherent {
                    type_path: TypePath::parse(&owner).expect("the source path must parse"),
                },
                ..key("describe")
            };
            let module = vec![
                (public, Visibility::PublicContract, ExplicitInputs::Present),
                (
                    key("is_large"),
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ];

            let error = map_private(&target(), &module, &inventory())
                .expect_err("the unprojectable public scope must refuse");

            assert!(matches!(error, Error::Model { .. }));
        }

        #[test]
        fn refuses_a_public_scope_whose_class_has_no_test() {
            let inventory = inventory();
            let token_only = vec![
                (
                    key_in("alpha", "issue_token"),
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
                (
                    key_in("alpha", "is_large"),
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ];
            let alpha_private = {
                let id = FunctionId {
                    key: key_in("alpha", "is_large"),
                    file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                    span: SourceRange::new(0, 32).expect("the span must build"),
                };
                TargetFunction::new(
                    id,
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("an active function must become a target")
            };

            let error = map_private(&alpha_private, &token_only, &inventory)
                .expect_err("a scope with no property class must refuse");

            assert!(
                error.to_string().contains("no property contract"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn accepts_unit_only_when_every_public_contract_has_no_explicit_inputs() {
            let zero_input_scope = vec![
                (
                    key_in("alpha", "issue_token"),
                    Visibility::PublicContract,
                    ExplicitInputs::None,
                ),
                (
                    key_in("alpha", "is_large"),
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ];
            let private = {
                let id = FunctionId {
                    key: key_in("alpha", "is_large"),
                    file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                    span: SourceRange::new(0, 32).expect("the span must build"),
                };
                TargetFunction::new(
                    id,
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("an active function must become a target")
            };

            let contracts = map_private(&private, &zero_input_scope, &inventory())
                .expect("an all-zero-input public scope needs no property class");

            assert!(matches!(contracts, Contracts::UnitOnly { .. }));
        }

        #[test]
        fn retains_properties_for_an_all_zero_input_public_scope_when_authored() {
            let zero_input_scope = vec![
                (
                    key("describe"),
                    Visibility::PublicContract,
                    ExplicitInputs::None,
                ),
                (
                    key("is_large"),
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ];

            let contracts = map_private(&target(), &zero_input_scope, &inventory())
                .expect("authored optional properties must map");

            assert!(matches!(contracts, Contracts::UnitAndProperty { .. }));
            let property = contracts
                .property()
                .expect("the authored property set must remain");
            assert_eq!(property.count(), 1);
        }

        #[test]
        fn refuses_an_ignored_optional_property_in_a_private_scope() {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            let inventory = parse(OPTIONAL_IGNORED, &runner).expect("the inventory must parse");
            let zero_input_scope = vec![
                (
                    key_in("alpha", "issue_token"),
                    Visibility::PublicContract,
                    ExplicitInputs::None,
                ),
                (
                    key_in("alpha", "is_large"),
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ];
            let private = {
                let id = FunctionId {
                    key: key_in("alpha", "is_large"),
                    file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                    span: SourceRange::new(0, 32).expect("the span must build"),
                };
                TargetFunction::new(
                    id,
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("an active function must become a target")
            };

            let error = map_private(&private, &zero_input_scope, &inventory)
                .expect_err("an authored optional property cannot be ignored");

            assert!(error.to_string().contains("ignored_probe"));
        }

        #[test]
        fn refuses_a_public_scope_with_no_unit_test() {
            let inventory = inventory();
            let absent = vec![
                (
                    key("absent"),
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
                (
                    key("is_large"),
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ];

            let error = map_private(&target(), &absent, &inventory)
                .expect_err("a scope with no unit class must refuse");

            assert!(error.to_string().contains("no unit contract"));
        }

        #[test]
        fn ignores_a_public_contract_in_another_module() {
            let inventory = inventory();
            let mut nested = module();
            let mut other = key("describe");
            other.module_path = ModulePath::parse("inner").expect("the module path must parse");
            nested.push((other, Visibility::PublicContract, ExplicitInputs::Present));

            let pair =
                map_private(&target(), &nested, &inventory).expect("the public scope must map");

            assert_eq!(pair.unit().scope(), "tests::describe");
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "generated values and fixed fixture identities must satisfy their constructors"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "property fixtures precede the contract module that exercises them"
)]
mod proptests {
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

    fn inventory_from(raw: &str) -> TestInventory {
        let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
        parse(raw, &runner).expect("the inventory must parse")
    }

    fn inventory() -> TestInventory {
        inventory_from(LIST_ALL)
    }

    fn key(package: &str, name: &str) -> FunctionKey {
        FunctionKey {
            target: CargoTarget {
                package: PackageName::parse(package).expect("the package must parse"),
                name: TargetName::parse(package).expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner: Owner::Free,
            name: Identifier::parse(name).expect("the function name must parse"),
        }
    }

    fn target(package: &str) -> TargetFunction {
        TargetFunction::new(
            FunctionId {
                key: key(package, "private_helper"),
                file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                span: SourceRange::new(0, 64).expect("the span must build"),
            },
            Visibility::PrivateImplementation,
            ExplicitInputs::Present,
            &CfgActivity::Active,
        )
        .expect("the active helper must become a target")
    }

    fn module(
        package: &str,
        contract: &str,
        inputs: ExplicitInputs,
    ) -> Vec<(FunctionKey, Visibility, ExplicitInputs)> {
        vec![
            (key(package, contract), Visibility::PublicContract, inputs),
            (
                key(package, "private_helper"),
                Visibility::PrivateImplementation,
                ExplicitInputs::Present,
            ),
        ]
    }

    mod map_private {
        use super::{OPTIONAL_IGNORED, inventory, inventory_from, key, module, target};
        use crate::contracts::private::map_private;
        use crate::contracts::public::Contracts;
        use crate::model::function::{ExplicitInputs, FunctionKey, Owner, TypePath, Visibility};
        use proptest::prelude::{ProptestConfig, any, prop_assert, proptest};

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn every_public_scope_shape_is_explicitly_mapped_or_refused(reverse in any::<bool>()) {
                let mut cases = vec![
                    ("beta", "describe", ExplicitInputs::Present),
                    ("beta", "describe", ExplicitInputs::None),
                    ("alpha", "issue_token", ExplicitInputs::None),
                ];
                if reverse {
                    cases.reverse();
                }
                let mapped = cases
                    .into_iter()
                    .map(|(package, contract, inputs)| {
                        map_private(
                            &target(package),
                            &module(package, contract, inputs),
                            &inventory(),
                        )
                    })
                    .collect::<Vec<_>>();
                let empty = map_private(&target("beta"), &[], &inventory());
                let missing_unit = map_private(
                    &target("alpha"),
                    &module("alpha", "absent_function", ExplicitInputs::Present),
                    &inventory(),
                );
                let missing_property = map_private(
                    &target("alpha"),
                    &module("alpha", "issue_token", ExplicitInputs::Present),
                    &inventory(),
                );
                let ignored_optional = map_private(
                    &target("alpha"),
                    &module("alpha", "issue_token", ExplicitInputs::None),
                    &inventory_from(OPTIONAL_IGNORED),
                );
                let owner = format!("{}a", "aA".repeat(127));
                let public = FunctionKey {
                    owner: Owner::Inherent {
                        type_path: TypePath::parse(&owner).expect("the source owner must parse"),
                    },
                    ..key("beta", "describe")
                };
                let unprojectable = map_private(
                    &target("beta"),
                    &[
                        (public, Visibility::PublicContract, ExplicitInputs::Present),
                        (
                            key("beta", "private_helper"),
                            Visibility::PrivateImplementation,
                            ExplicitInputs::Present,
                        ),
                    ],
                    &inventory(),
                );

                prop_assert!(matches!(
                    mapped.first(),
                    Some(Ok(Contracts::UnitAndProperty { .. } | Contracts::UnitOnly { .. }))
                ), "the first mapped scope must have an applicable contract shape");
                prop_assert!(mapped.iter().all(Result::is_ok));
                prop_assert!(empty.is_err());
                prop_assert!(missing_unit.is_err());
                prop_assert!(missing_property.is_err());
                prop_assert!(ignored_optional.is_err());
                prop_assert!(unprojectable.is_err());
            }
        }
    }
}
