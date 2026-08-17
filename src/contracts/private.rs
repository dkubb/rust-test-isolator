//! Private contract mapping (ARCHITECTURE Section 8.3).
//!
//! A private function has no contract module of its own. The
//! convention never invents `tests::<private_name>`: the mapper finds
//! every public contract in the same production source module and
//! scopes the private target to the union of those contracts. Default
//! and coverage tasks use the unit and property unions; mutation tasks
//! use the unit union alone.
//!
//! An empty public scope is a contract failure, not an empty run: a
//! private function whose module exposes nothing cannot be reached
//! through any public contract, so there is nothing to verify it with.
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
use crate::model::contract::{Property, Unit};
use crate::model::function::{ExplicitInputs, FunctionKey, TargetFunction, Visibility};

/// Maps one private target function onto the public contracts of its
/// own source module.
///
/// `module` lists every function the target's module declares,
/// including the target itself; only the public ones become scope, and
/// the private target never scopes itself.
///
/// # Errors
///
/// Returns a refusal when the module exposes no public contract, a
/// required scoped class has no test, a selected test is ignored, or the
/// selected scope contradicts the validated model.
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
        .collect::<Vec<_>>();
    let property_prefixes = public
        .iter()
        .map(|contract| prefix_of(contract.0))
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

/// The public contract prefixes of one target's own source module.
///
/// # Errors
///
/// Returns [`Error::EmptyPublicScope`] when the module exposes no
/// public contract other than the private target itself.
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
        use crate::contracts::public::Contracts;
        use crate::model::contract::TestId;
        use crate::model::function::{
            CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
            ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName,
            Visibility,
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

            assert!(
                error.to_string().contains("exposes no public contract"),
                "unexpected rendering: {error}"
            );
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
